// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The driver's sequences against the fake Substrate: the calls a gateway
//! request makes, their order, and what the driver keeps.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use openshell_core::driver_utils::{
    CONDITION_STOPPED, CONDITION_WORKSPACE_VALIDATION_FAILED, WORKSPACE_VALIDATION_FAILED_MESSAGE,
};
use openshell_core::proto::compute::v1::{
    CreateSandboxRequest, DeleteSandboxRequest, DriverSandbox, DriverSandboxSpec,
    DriverSandboxTemplate, EnsureWorkspaceRequest, GetSandboxRequest, ListSandboxesRequest,
    StartSandboxRequest, StopSandboxRequest, SuspendSandboxRequest, WatchSandboxesRequest,
    compute_driver_server::ComputeDriver, watch_sandboxes_event::Payload,
};
use openshell_supervisor_control::SandboxInstancePhaseReport;
use tokio_stream::StreamExt;
use tonic::{Code, Request, Status};

use crate::ateapi::{self, ActorState};
use crate::conditions::actor_to_driver_sandbox;
use crate::config::{self, Config};
use crate::fake::{CRASH_MESSAGE, FakeControl};
use crate::frontapi::Term;
use crate::launches::tests::{Pooled, pooled_of};
use crate::launches::{Launches, Since};
use crate::leaf::tests::{ca, ca_until, client_key};
use crate::plan::tests::{launch_authentication, launch_of};
use crate::registry::{
    ExplicitStop, Failed, LaunchState, Launched, Owed, Registry, Source, Target, View,
};
use crate::tickets::{Answer, Cause, Reported, Tickets};
use crate::watch::{Notice, Notices, WatchStream};
use crate::{SubstrateComputeDriver, plan, shape, startup, substrate};

mod create;
mod delete;
mod overlap;
mod recover;
mod repair;
mod start;
mod stop;
mod watch;

struct Fixture {
    _dir: Arc<tempfile::TempDir>,
    fake: Arc<FakeControl>,
    tickets: Arc<Tickets>,
    driver: SubstrateComputeDriver,
    /// The supervisor pool that the driver launches into.
    pooled: Pooled,
    /// The generation that the agent of an actor took at a boot, as
    /// `<actor> <generation>`, oldest first.
    took: Arc<Mutex<Vec<String>>>,
}

fn config() -> Config {
    config::tests::example()
}

const HOUR: Duration = Duration::from_secs(60 * 60);

fn fixture() -> Fixture {
    fixture_of(ca("agents"), SystemTime::now)
}

/// A driver whose CA of the agents is in its last day: it signs nothing.
fn fixture_of_a_ca_that_ends() -> Fixture {
    fixture_of(ca_until(SystemTime::now() + 23 * HOUR), SystemTime::now)
}

/// What a create and a start answer for a CA that signs nothing.
fn no_ca(result: Result<(), Status>) -> bool {
    let err = result.unwrap_err();
    let text = err.message();
    err.code() == Code::FailedPrecondition
        && text.starts_with("the certificate of the CA is valid until ")
        && text.ends_with(", and that is less than 24 h from now")
}

/// With `agents_ca` as the CA of the agents, and `now` as its clock.
fn fixture_of(
    agents_ca: (String, String),
    now: impl Fn() -> SystemTime + Send + Sync + 'static,
) -> Fixture {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    fixture_on(dir, Arc::default(), agents_ca, now)
}

/// `fixture_of`, on the state directory `dir` and against `fake`, whose
/// agents ask this driver from now on.
fn fixture_on(
    dir: Arc<tempfile::TempDir>,
    fake: Arc<FakeControl>,
    agents_ca: (String, String),
    now: impl Fn() -> SystemTime + Send + Sync + 'static,
) -> Fixture {
    let tickets = Arc::new(Tickets::default());
    let registry = Arc::new(Registry::open(dir.path().join("sandboxes")).unwrap());
    let took = Arc::new(Mutex::new(Vec::new()));
    let pooled = pooled_of(
        registry.clone(),
        tickets.clone(),
        Notices::default(),
        fake.clone(),
        agents_ca,
        now,
    );
    fake.at_wakeup({
        let (launches, tickets, took) = (pooled.launches.clone(), tickets.clone(), took.clone());
        move |name, uid| {
            let (launches, tickets, took) = (launches.clone(), tickets.clone(), took.clone());
            async move {
                if let Some(generation) = agent(&launches, &tickets, &name, &uid).await {
                    took.lock().unwrap().push(format!("{name} {generation}"));
                }
            }
        }
    });
    let driver = SubstrateComputeDriver::new(
        config(),
        plan::Gateway::default(),
        shape::tests::key(),
        fake.clone(),
        pooled.launches.clone(),
    );
    Fixture {
        _dir: dir,
        fake,
        tickets,
        driver,
        pooled,
        took,
    }
}

/// What the agent of an actor does at a boot, while a start is under way
/// for it: it asks for its manifest, with a new key for its relay, and says
/// where the workload starts. As the endpoint does for the first question
/// of a boot, the pool gets the launch. The generation of the manifest.
async fn agent(
    launches: &Arc<Launches>,
    tickets: &Tickets,
    name: &str,
    uid: &str,
) -> Option<String> {
    let key = crate::leaf::spki_der(&client_key().1).unwrap();
    let asked = tickets.ask(name, uid, "/sandbox", &key.tls_spki(), || Ok(()));
    let Answer::First { launch, outcome } = asked else {
        return None;
    };
    let publish = |manifest: &wire::Manifest| {
        outcome.send_replace(Some(Ok(manifest.clone())));
    };
    let launched = launches.launch(name, uid, &launch, "/sandbox", &key, publish);
    match launched.await {
        Ok(manifest) => Some(manifest.generation),
        Err(text) => {
            let kept = |cause: Cause<'_>, text: String| launches.keep(name, uid, cause, &text);
            tickets.launch_failed(name, uid, &launch, text.clone(), kept);
            outcome.send_replace(Some(Err(text)));
            None
        }
    }
}

fn sandbox(id: &str) -> DriverSandbox {
    DriverSandbox {
        id: id.to_string(),
        name: format!("name-of-{id}"),
        spec: Some(DriverSandboxSpec {
            template: Some(DriverSandboxTemplate {
                image: "img@sha256:abc".to_string(),
                ..Default::default()
            }),
            launch_authentication: launch_authentication("generation-1"),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The template of every `sandbox()`.
fn template_name() -> String {
    let config = config();
    shape::name(&shape::template(
        &config,
        &shape::tests::key(),
        "img@sha256:abc",
        config.size.default,
    ))
}

/// The conditions of `sandbox`: the type, the status and the reason of each.
fn rows(sandbox: &DriverSandbox) -> Vec<[&str; 3]> {
    let conditions = &sandbox.status.as_ref().unwrap().conditions;
    conditions
        .iter()
        .map(|c| [c.r#type.as_str(), c.status.as_str(), c.reason.as_str()])
        .collect()
}

/// `sandbox` is Stopped, and its `Ready` row has the message `text`.
#[track_caller]
fn stopped_with(sandbox: &DriverSandbox, text: &str) {
    let ready = ["Ready", "False", CONDITION_STOPPED];
    assert_eq!(rows(sandbox), [["Suspended", "True", "Suspended"], ready]);
    let conditions = &sandbox.status.as_ref().unwrap().conditions;
    assert_eq!(conditions[1].message, text);
}

fn has(sandbox: &DriverSandbox, r#type: &str, status: &str) -> bool {
    sandbox
        .status
        .as_ref()
        .unwrap()
        .conditions
        .iter()
        .any(|c| c.r#type == r#type && c.status == status)
}

impl Fixture {
    /// The driver of a new process on the state directory of this one,
    /// after what a driver does when it starts. Its pool knows no
    /// withdrawal of the process before it.
    async fn again(&self) -> Fixture {
        let again = fixture_on(
            self._dir.clone(),
            self.fake.clone(),
            ca("agents"),
            SystemTime::now,
        );
        again.driver.recover(&self.live().await);
        again
    }

    /// The names of the actors of the driver, as its start lists them.
    async fn live(&self) -> HashSet<String> {
        let atespace = config().substrate.atespace;
        let live = startup::live_actors(&*self.fake, &atespace).await;
        live.unwrap()
    }

    async fn create(&self, id: &str) -> Result<(), Status> {
        let request = CreateSandboxRequest {
            sandbox: Some(sandbox(id)),
        };
        self.driver.create_sandbox(Request::new(request)).await?;
        Ok(())
    }

    async fn stop(&self, id: &str) -> Result<(), Status> {
        let request = StopSandboxRequest {
            sandbox_id: id.to_string(),
            ..Default::default()
        };
        self.driver.stop_sandbox(Request::new(request)).await?;
        Ok(())
    }

    async fn start(&self, id: &str, generation: &str) -> Result<(), Status> {
        let request = StartSandboxRequest {
            sandbox_id: id.to_string(),
            launch_authentication: launch_authentication(generation),
            sandbox: Some(sandbox(id)),
            ..Default::default()
        };
        self.driver.start_sandbox(Request::new(request)).await?;
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<bool, Status> {
        let request = DeleteSandboxRequest {
            sandbox_id: id.to_string(),
            ..Default::default()
        };
        let response = self.driver.delete_sandbox(Request::new(request)).await?;
        Ok(response.into_inner().deleted)
    }

    async fn watch(&self) -> WatchStream {
        self.driver
            .watch_sandboxes(Request::new(WatchSandboxesRequest {}))
            .await
            .unwrap()
            .into_inner()
    }

    async fn get(&self, id: &str) -> DriverSandbox {
        let request = GetSandboxRequest {
            sandbox_id: id.to_string(),
            ..Default::default()
        };
        let got = self.driver.get_sandbox(Request::new(request)).await;
        got.unwrap().into_inner().sandbox.unwrap()
    }

    /// The launch of the current boot of the sandbox.
    fn launch(&self, id: &str) -> Launched {
        self.driver.registry.launch(id).unwrap()
    }

    /// The launch of `s1` names no activation, as one of a driver that
    /// kept none. The launch.
    fn names_no_activation(&self) -> Launched {
        let unbound = |view: &View| {
            let launch = view.launch.clone()?;
            Some(View {
                launch: Some(Launched {
                    activation_uid: None,
                    ..launch
                }),
                ..view.clone()
            })
        };
        let view = self.driver.registry.change("s1", unbound);
        view.unwrap().unwrap().launch.unwrap()
    }

    /// The explicit stop that the registry has for `s1`.
    fn mark(&self) -> Option<ExplicitStop> {
        self.driver.registry.view("s1").unwrap().stop
    }

    /// What the front gets for the route of `launch` that it holds.
    fn term(&self, launch: &Launched) -> Term {
        let terms = self
            .pooled
            .launches
            .terms(std::slice::from_ref(&launch.route));
        terms.unwrap().routes.remove(&launch.route).unwrap()
    }

    /// The boot of `launch` is over for the front and for the pool.
    fn is_over(&self, launch: &Launched) -> bool {
        let retired = self.launch("s1").state == LaunchState::Retired;
        let gone = self.term(launch) == Term::Gone && !self.admits(launch);
        retired && gone && self.pooled.withdrawn(&launch.route)
    }

    /// What the front gets for a new connection of the route of `launch`.
    fn admits(&self, launch: &Launched) -> bool {
        let admitted = self
            .pooled
            .launches
            .admit(&launch.route, &launch.leaf_sha256);
        admitted.is_ok()
    }

    /// What the agent took since the last call.
    fn take_took(&self) -> Vec<String> {
        std::mem::take(&mut self.took.lock().unwrap())
    }

    /// The agent took one launch since the last call, for the generation
    /// `of` of the gateway. The generation of the launch.
    fn took_one(&self, of: &str) -> String {
        let took = self.take_took();
        let [one] = took.as_slice() else {
            panic!("not one launch: {took:?}");
        };
        assert!(one.starts_with(&format!("s1 {of}-")), "{one}");
        one["s1 ".len()..].to_string()
    }

    fn state(&self, id: &str) -> Option<ActorState> {
        self.fake.actor_state(id)
    }
}

/// The generation of the launch that the agent of the first actor of `id`
/// gets now.
fn generation_of(tickets: &Tickets, id: &str) -> Option<String> {
    match tickets.ask(id, "uid-1", "/sandbox", &client_key().1, || Ok(())) {
        Answer::First { launch, .. } => Some(launch.generation),
        Answer::NoTicket => None,
        other => panic!("{other:?}"),
    }
}

/// The text of the cause that the registry has for `s1`.
fn cause_text(f: &Fixture) -> Option<String> {
    let view = f.driver.registry.view("s1")?;
    view.failed.map(|failed| failed.text)
}

/// What the driver does with a report of the agent of the first actor of
/// `s1`, as the endpoint gives it to the tickets.
fn reported(launches: &Arc<Launches>, about: Option<&str>, text: &str) -> Reported {
    let kept = |cause: Cause<'_>, text: String| launches.keep("s1", "uid-1", cause, &text);
    let tickets = &launches.tickets;
    tickets.report("s1", "uid-1", about, text.to_string(), kept)
}

/// What a hook of the fake reads of the launch of `s1` and of the pool: the
/// state of the launch, and whether the pool stops the instance of `route`.
fn seen_at(f: &Fixture, route: &str) -> impl Fn() -> (LaunchState, bool) + Send + 'static {
    let (registry, supervision) = (f.driver.registry.clone(), f.pooled.supervision.clone());
    let route = route.to_string();
    move || {
        let withdrawals = supervision.controller().pool_withdrawals();
        let state = registry.launch("s1").unwrap().state;
        (state, withdrawals.contains(&route))
    }
}

/// The next event of a watch. The paused clock moves while the test waits.
async fn next(events: &mut WatchStream) -> Payload {
    tokio::time::timeout(Duration::from_secs(60), events.next())
        .await
        .expect("no watch event in 60 s")
        .expect("the watch ended")
        .expect("the watch failed")
        .payload
        .unwrap()
}

async fn next_sandbox(events: &mut WatchStream) -> DriverSandbox {
    match next(events).await {
        Payload::Sandbox(event) => event.sandbox.unwrap(),
        other => panic!("not a sandbox event: {other:?}"),
    }
}

/// A pending explicit stop of the first actor of a name.
fn pending(target: Target) -> Option<ExplicitStop> {
    Some(ExplicitStop {
        actor_uid: "uid-1".to_string(),
        target,
        confirmed: false,
    })
}

/// `pending`, confirmed.
fn confirmed(target: Target) -> Option<ExplicitStop> {
    pending(target).map(|stop| ExplicitStop {
        confirmed: true,
        ..stop
    })
}

/// `s1` runs a later boot of the same actor, after an operator's suspend
/// and resume. The activation of that boot.
fn a_later_boot(fake: &FakeControl) -> String {
    fake.set_actor_state("s1", ActorState::Suspended);
    fake.set_actor_state("s1", ActorState::Running);
    fake.activation("s1")
}

/// The reads of `s1` name no activation from now on.
fn no_activation(fake: &FakeControl) {
    fake.edit_actor("s1", |actor| {
        actor.status.as_mut().unwrap().worker_assignment = None;
    });
}

/// The reads of `s1` name no version until the next write of the actor.
fn no_version(fake: &FakeControl) {
    fake.edit_actor("s1", |actor| actor.metadata.as_mut().unwrap().version = 0);
}

/// The reads of `s1` name the uid `uid` from now on.
fn with_uid(fake: &FakeControl, uid: &str) {
    fake.edit_actor("s1", |actor| {
        actor.metadata.as_mut().unwrap().uid = uid.to_string();
    });
}

fn no_connection() -> Status {
    Status::unavailable("no connection")
}

/// Substrate's answer while another operation holds the actor.
fn held() -> Status {
    Status::aborted("another operation is in progress for this actor")
}

/// Substrate's answer to a resume that lost each claim of a worker.
fn lost_claim() -> Status {
    Status::aborted("concurrent update conflict, please retry: persistence: version conflict")
}

/// Substrate's answer to a resume while each worker has an actor.
fn no_room() -> Status {
    Status::resource_exhausted("no worker has room for the actor")
}
