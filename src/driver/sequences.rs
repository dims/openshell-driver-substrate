// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The driver's sequences against the fake Substrate: the calls a gateway
//! request makes, their order, and what the driver keeps.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use openshell_core::proto::compute::v1::{
    CreateSandboxRequest, DeleteSandboxRequest, DriverSandbox, DriverSandboxSpec,
    DriverSandboxTemplate, EnsureWorkspaceRequest, GetSandboxRequest, ListSandboxesRequest,
    StartSandboxRequest, StopSandboxRequest, SuspendSandboxRequest, WatchSandboxesRequest,
    compute_driver_server::ComputeDriver, watch_sandboxes_event::Payload,
};
use tokio_stream::StreamExt;
use tonic::{Code, Request, Status};

use crate::ateapi::{self, ActorState};
use crate::config::{self, Config};
use crate::fake::{CRASH_MESSAGE, FakeControl};
use crate::plan::tests::launch_authentication;
use crate::registry::Registry;
use crate::tickets::{Answer, Reported, Tickets};
use crate::watch::{Notice, Notices, WatchStream};
use crate::{SubstrateComputeDriver, endpoint, plan, shape, substrate};

struct Fixture {
    _dir: tempfile::TempDir,
    fake: Arc<FakeControl>,
    tickets: Arc<Tickets>,
    driver: SubstrateComputeDriver,
    /// The generation that the agents of an actor took at a boot, as
    /// `<actor> <generation>`, oldest first.
    took: Arc<Mutex<Vec<String>>>,
}

fn config() -> Config {
    config::tests::example()
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let tickets = Arc::new(Tickets::default());
    let registry = Arc::new(Registry::open(dir.path().join("sandboxes")).unwrap());
    let fake = Arc::new(FakeControl::default());
    let took = Arc::new(Mutex::new(Vec::new()));
    fake.at_wakeup({
        let (tickets, took) = (tickets.clone(), took.clone());
        move |name, uid| {
            if let Some(generation) = agents(&tickets, name, uid) {
                took.lock().unwrap().push(format!("{name} {generation}"));
            }
        }
    });
    let driver = SubstrateComputeDriver::new(
        config(),
        plan::Gateway::default(),
        shape::tests::key(),
        fake.clone(),
        tickets.clone(),
        registry,
        Notices::default(),
    );
    Fixture {
        _dir: dir,
        fake,
        tickets,
        driver,
        took,
    }
}

/// What the two agents of an actor do at a boot, while a start is under
/// way for it: each takes its part of the launch. The one of the sandbox
/// container says where the workload starts. The generation of the launch.
fn agents(tickets: &Tickets, name: &str, uid: &str) -> Option<String> {
    let mut generation = None;
    for (role, workdir) in [
        (wire::Role::Sandbox, Some("/sandbox")),
        (wire::Role::Supervisor, None),
    ] {
        let manifest = endpoint::part(tickets, (name, uid), role, workdir).ok()?;
        generation = Some(manifest.generation);
    }
    generation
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

    /// What the agents took since the last call.
    fn take_took(&self) -> Vec<String> {
        std::mem::take(&mut self.took.lock().unwrap())
    }

    /// The agents took one launch since the last call, for the generation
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

/// The generation of the part that the sandbox container's agent of the
/// first actor of `id` gets now.
fn generation_of(tickets: &Tickets, id: &str) -> Option<String> {
    match tickets.ask(id, "uid-1", wire::Role::Sandbox, Some("/sandbox")) {
        Answer::Part(manifest) => Some(manifest.generation),
        Answer::NoTicket => None,
        other => panic!("{other:?}"),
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

#[tokio::test]
async fn create_makes_the_template_the_actor_and_the_policy_and_resumes_with_a_ticket() {
    let f = fixture();
    f.create("s1").await.unwrap();

    let t = template_name();
    assert_eq!(
        f.fake.take_calls(),
        [
            format!("CreateActorTemplate {t}"),
            "CreateActor s1".to_string(),
            "GetActor s1".to_string(),
            "CreateActorEgressPolicy s1".to_string(),
            "ResumeActor s1".to_string(),
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    // The agents get the launch during the resume only.
    f.took_one("generation-1");
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test]
async fn create_records_the_name_before_the_actor_exists() {
    let f = fixture();
    // The create ends at CreateActor: the name is on the disk before it.
    f.fake
        .fail_next("CreateActor", Status::unavailable("no connection"));
    f.create("s1").await.unwrap_err();
    assert_eq!(
        f.driver.registry.names().get("s1").map(String::as_str),
        Some("name-of-s1")
    );
    // The create ends right after CreateActor: what a watch poll between
    // the two calls sees.
    f.fake
        .fail_next("GetActor", Status::unavailable("no connection"));
    f.create("s1").await.unwrap_err();

    let listed = f
        .driver
        .list_sandboxes(Request::new(ListSandboxesRequest::default()))
        .await
        .unwrap()
        .into_inner()
        .sandboxes;
    let ids: Vec<(&str, &str)> = listed
        .iter()
        .map(|s| (s.id.as_str(), s.name.as_str()))
        .collect();
    assert_eq!(ids, [("s1", "name-of-s1")]);
}

#[tokio::test]
async fn create_refuses_an_id_that_is_no_file_name_and_makes_no_actor() {
    let f = fixture();
    let err = f.create("a/b").await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err}");
    let calls = f.fake.take_calls();
    assert!(
        !calls.iter().any(|call| call.starts_with("CreateActor ")),
        "{calls:?}"
    );
}

#[tokio::test]
async fn create_again_updates_the_egress_policy_and_resumes_and_refuses_the_actor_of_another_template()
 {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();

    // The operator let the workloads reach one more host between the two
    // creates.
    let mut config = config();
    config.network.egress.push(config::EgressHost {
        host: "model.example".to_string(),
        port: 443,
        tls: true,
    });
    let rules = shape::egress_rules(&config, None).0;
    let driver = SubstrateComputeDriver::new(
        config,
        plan::Gateway::default(),
        shape::tests::key(),
        f.fake.clone(),
        f.tickets.clone(),
        f.driver.registry.clone(),
        Notices::default(),
    );
    let request = CreateSandboxRequest {
        sandbox: Some(sandbox("s1")),
    };
    driver.create_sandbox(Request::new(request)).await.unwrap();
    let t = template_name();
    assert_eq!(
        f.fake.take_calls(),
        [
            format!("CreateActorTemplate {t}"),
            "CreateActor s1".to_string(),
            "GetActor s1".to_string(),
            "CreateActorEgressPolicy s1".to_string(),
            "GetActorEgressPolicy s1".to_string(),
            "UpdateActorEgressPolicy s1".to_string(),
            // The actor of the first create runs.
            "SuspendActor s1".to_string(),
            "ResumeActor s1".to_string(),
        ]
    );
    assert_eq!(f.fake.policy_rules("s1"), Some(rules));

    f.fake
        .add_actor("s2", "oshl-another", ActorState::Suspended);
    let err = f.create("s2").await.unwrap_err();
    assert_eq!(err.code(), Code::AlreadyExists);
    assert_eq!(f.fake.take_calls().last().unwrap(), "GetActor s2");
    assert_eq!(f.state("s2"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn create_gives_the_actor_the_hosts_of_its_policy_when_the_configuration_says_so() {
    let f = fixture();
    let mut config = config();
    config.network.egress_from_policy = true;
    let notices = Notices::default();
    let mut events = notices.subscribe();
    let driver = SubstrateComputeDriver::new(
        config.clone(),
        plan::Gateway::default(),
        shape::tests::key(),
        f.fake.clone(),
        f.tickets.clone(),
        f.driver.registry.clone(),
        notices,
    );
    let policy = shape::tests::policy(&[("pypi.org", 443, &[]), ("**.example.com", 443, &[])]);
    let mut sandbox = sandbox("s1");
    sandbox.spec.as_mut().unwrap().policy = Some(policy.clone());
    let request = CreateSandboxRequest {
        sandbox: Some(sandbox),
    };
    driver.create_sandbox(Request::new(request)).await.unwrap();

    let (rules, _) = shape::egress_rules(&config, Some(&policy));
    assert_eq!(rules.len(), shape::egress_rules(&config, None).0.len() + 1);
    assert_eq!(f.fake.policy_rules("s1"), Some(rules));
    let Ok(Notice::Platform(of)) = events.try_recv() else {
        panic!("a platform event");
    };
    let event = of.event.unwrap();
    assert_eq!(
        [&of.sandbox_id, &event.r#type, &event.reason],
        ["s1", "Warning", "EgressSkipped"]
    );
    assert_eq!(
        event.message,
        r#"the egress policy of the actor has no rule for: "**.example.com":443"#
    );
}

#[tokio::test]
async fn create_stops_at_a_template_that_substrate_refuses() {
    let f = fixture();
    f.fake.fail_next(
        "CreateActorTemplate",
        Status::invalid_argument("the image has no digest"),
    );
    let err = f.create("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(err.message().contains("the image has no digest"), "{err}");
    assert_eq!(
        f.fake.take_calls(),
        [format!("CreateActorTemplate {}", template_name())]
    );
}

#[tokio::test]
async fn stop_suspends_and_reverts_a_crashed_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));

    f.start("s1", "generation-2").await.unwrap();
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.fake.take_calls();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "RevertActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn a_stop_before_the_first_snapshot_leaves_a_sandbox_that_waits_for_its_start() {
    let f = fixture();
    f.create("s1").await.unwrap();
    // The worker of the actor died.
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.stop("s1").await.unwrap();
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    let waits = f.get("s1").await;
    assert!(!has(&waits, "Suspended", "True"), "{waits:?}");
    let reason = &waits.status.as_ref().unwrap().conditions[0].reason;
    assert_eq!(reason, "DependenciesNotReady");

    f.fake.take_calls();
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
    assert!(has(&f.get("s1").await, "Ready", "True"));
}

#[tokio::test]
async fn a_crashed_actor_reports_substrates_reason() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.set_actor_state("s1", ActorState::Crashed);
    let request = GetSandboxRequest {
        sandbox_id: "s1".to_string(),
        ..Default::default()
    };
    let got = f.driver.get_sandbox(Request::new(request)).await.unwrap();
    let conditions = got.into_inner().sandbox.unwrap().status.unwrap().conditions;
    let [ready] = conditions.as_slice() else {
        panic!("{conditions:?}");
    };
    assert_eq!(
        (ready.r#type.as_str(), ready.status.as_str()),
        ("Ready", "False")
    );
    assert!(ready.message.contains(CRASH_MESSAGE), "{}", ready.message);
}

#[tokio::test]
async fn suspend_is_refused_and_touches_no_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    let request = SuspendSandboxRequest {
        sandbox: "s1".to_string(),
    };
    let status = f
        .driver
        .suspend_sandbox(Request::new(request))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
    assert!(f.fake.take_calls().is_empty());
}

#[tokio::test]
async fn stop_tries_once_more_after_aborted() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    for _ in 0..2 {
        f.fake.fail_next(
            "SuspendActor",
            Status::aborted("another operation is in progress for this actor"),
        );
    }
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "SuspendActor s1",
            "GetActor s1",
            "SuspendActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn stop_finishes_a_revert_that_an_earlier_call_left_under_way() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.set_actor_state("s1", ActorState::Reverting);
    f.fake.take_calls();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "RevertActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn stop_does_not_revert_an_actor_that_runs_again_after_the_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.fake.take_calls();
    // An operator's revert and resume.
    f.fake.before("RevertActor", |fake| {
        fake.set_actor_state("s1", ActorState::Running);
    });
    f.stop("s1").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "RevertActor s1",
            "GetActor s1",
            "SuspendActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn stop_does_not_revert_a_later_actor_of_the_name_at_the_same_version() {
    let f = fixture();
    let t = template_name();
    f.fake.add_actor("s1", &t, ActorState::Crashed);
    f.fake.before("RevertActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Running);
    });
    f.stop("s1").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "RevertActor s1",
            "GetActor s1",
            "SuspendActor s1"
        ]
    );
}

#[tokio::test]
async fn create_does_not_resume_a_later_actor_of_the_name() {
    let f = fixture();
    let t = template_name();
    f.fake.before("ResumeActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Suspended);
    });
    let err = f.create("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn stop_decides_again_and_start_fails_when_a_later_actor_has_the_name() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    let t = template_name();
    let again = move |state| move |fake: &FakeControl| fake.add_actor("s1", &t, state);

    // The stop reads the new actor and suspends it.
    f.fake
        .before("SuspendActor", again.clone()(ActorState::Running));
    f.stop("s1").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "SuspendActor s1",
            "GetActor s1",
            "SuspendActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));

    // The ticket of a start is bound to the actor it read.
    f.fake.before("ResumeActor", again(ActorState::Suspended));
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn start_plans_a_new_launch_and_resumes() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    f.take_took();
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    f.took_one("generation-2");
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test]
async fn start_refuses_an_actor_whose_policy_sends_the_token_with_no_tls() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The rule of a driver before TLS.
    let network = config().network;
    f.fake.set_policy_rules(
        "s1",
        vec![ateapi::EgressRule {
            http: Some(ateapi::HttpRule {
                hostnames: vec![network.launch_host],
                ports: Some(ateapi::Ports {
                    numbers: vec![i32::from(network.launch_port)],
                    ..Default::default()
                }),
                effects: None,
            }),
            ..Default::default()
        }],
    );
    f.fake.take_calls();
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn start_records_the_name_of_a_sandbox_that_the_registry_does_not_hold() {
    let f = fixture();
    // An actor of this driver with no entry in the state directory.
    f.fake
        .add_actor("s1", &template_name(), ActorState::Suspended);
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.driver.registry.names().get("s1").map(String::as_str),
        Some("name-of-s1")
    );
}

#[tokio::test]
async fn start_suspends_an_actor_that_runs_and_reverts_a_crashed_one_before_the_resume() {
    for (state, first) in [
        // The agents take a launch at a boot only.
        (ActorState::Running, "SuspendActor s1"),
        (ActorState::Suspending, "SuspendActor s1"),
        // A resume that the driver did not start: no agent got a launch.
        (ActorState::Crashed, "RevertActor s1"),
        (ActorState::Reverting, "RevertActor s1"),
    ] {
        let f = fixture();
        f.create("s1").await.unwrap();
        f.stop("s1").await.unwrap();
        f.fake.set_actor_state("s1", state);
        f.fake.take_calls();
        f.take_took();

        f.start("s1", "generation-2").await.unwrap();
        assert_eq!(
            f.fake.take_calls(),
            [
                "GetActor s1",
                "GetActorEgressPolicy s1",
                first,
                "ResumeActor s1"
            ]
        );
        assert_eq!(f.state("s1"), Some(ActorState::Running), "{state:?}");
        f.took_one("generation-2");
    }
}

#[tokio::test]
async fn a_start_whose_launch_the_agents_did_not_take_fails() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The actor runs when the resume of the driver comes: no boot.
    f.fake.before("ResumeActor", |fake| {
        fake.set_actor_state("s1", ActorState::Running);
    });
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        err.message(),
        "actor s1 runs, and its agents did not take the launch of this start"
    );

    f.start("s1", "generation-3").await.unwrap();
}

/// Substrate's answer to a resume that lost each claim of a worker.
fn lost_claim() -> Status {
    Status::aborted("concurrent update conflict, please retry: persistence: version conflict")
}

#[tokio::test]
async fn a_resume_goes_again_while_substrate_loses_the_claim_of_a_worker() {
    let f = fixture();
    for _ in 0..2 {
        f.fake.fail_next("ResumeActor", lost_claim());
    }
    f.create("s1").await.unwrap();
    let calls = f.fake.take_calls();
    assert_eq!(calls[calls.len() - 3..], ["ResumeActor s1"; 3], "{calls:?}");
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    f.took_one("generation-1");

    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    for _ in 0..3 {
        f.fake.fail_next("ResumeActor", lost_claim());
    }
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1"
        ]
    );
    f.took_one("generation-2");
}

#[tokio::test]
async fn a_resume_stops_at_the_fourth_lost_claim() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    for _ in 0..4 {
        f.fake.fail_next("ResumeActor", lost_claim());
    }
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(
        err.message(),
        "concurrent update conflict, please retry: persistence: version conflict; 4 resumes lost the claim of a worker"
    );
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

/// Substrate's answer to a resume while each worker has an actor.
fn no_room() -> Status {
    Status::resource_exhausted("no worker has room for the actor")
}

#[tokio::test(start_paused = true)]
async fn a_start_waits_for_a_worker_with_room_and_a_create_does_not() {
    let f = fixture();
    let began = tokio::time::Instant::now();
    f.fake.fail_next("ResumeActor", no_room());
    let err = f.create("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(err.message(), "no worker has room for the actor");
    assert_eq!(began.elapsed(), Duration::ZERO);
    f.fake.take_calls();

    for _ in 0..3 {
        f.fake.fail_next("ResumeActor", no_room());
    }
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(began.elapsed(), Duration::from_secs(6));
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1"
        ]
    );
    f.took_one("generation-2");
}

#[tokio::test(start_paused = true)]
async fn a_start_that_finds_no_room_in_two_minutes_fails_with_substrates_text() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    for _ in 0..61 {
        f.fake.fail_next("ResumeActor", no_room());
    }
    let began = tokio::time::Instant::now();
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(began.elapsed(), Duration::from_secs(120));
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(
        err.message(),
        "no worker has room for the actor; waited 120 s in 61 resumes"
    );
    assert_eq!(f.fake.take_calls().len(), 63);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test]
async fn a_failed_start_says_what_an_agent_reported() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The agent of the sandbox container has no child, and Substrate's
    // probe then ends the resume.
    let tickets = f.tickets.clone();
    f.fake.before("ResumeActor", move |_| {
        let text = "the sandbox container: no child".to_string();
        assert_eq!(tickets.report("s1", "uid-1", None, text), Reported::First);
    });
    f.fake.fail_next(
        "ResumeActor",
        Status::deadline_exceeded("the wakeup probe got no 200"),
    );
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::DeadlineExceeded);
    assert_eq!(
        err.message(),
        "the wakeup probe got no 200; an agent reported: the sandbox container: no child"
    );
}

/// The agents take the launch of the next boot, and the child of one ends.
/// That agent lets the wakeup end when the driver has its report, `text`.
/// The generation of that boot.
fn a_child_ends_at_the_next_boot(f: &Fixture, text: &'static str) -> Arc<Mutex<Option<String>>> {
    let (tickets, ended) = (f.tickets.clone(), Arc::new(Mutex::new(None)));
    f.fake.at_wakeup({
        let ended = ended.clone();
        move |name, uid| {
            let mut ended = ended.lock().unwrap();
            if let (Some(generation), None) = (agents(&tickets, name, uid), &*ended) {
                let reported = tickets.report(name, uid, Some(&generation), text.to_string());
                assert_eq!(reported, Reported::First);
                *ended = Some(generation);
            }
        }
    });
    ended
}

#[tokio::test]
async fn a_start_with_a_report_fails_and_frees_the_worker() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    let text = "the supervisor container: the child ended";
    let ended = a_child_ends_at_the_next_boot(&f, text);
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.message(),
        "actor s1 had no child in a container and is stopped again; an agent reported: the supervisor container: the child ended"
    );
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "GetActor s1",
            "RevertActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));

    // A later start has other keys. An agent of the boot that ended says
    // its report again while the resume of that start runs.
    let tickets = f.tickets.clone();
    f.fake.before("ResumeActor", move |_| {
        let generation = ended.lock().unwrap().clone().unwrap();
        let reported = tickets.report("s1", "uid-1", Some(&generation), text.to_string());
        assert_eq!(reported, Reported::Known);
    });
    f.start("s1", "generation-3").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
}

#[tokio::test]
async fn a_start_with_a_report_says_so_when_the_revert_fails() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    a_child_ends_at_the_next_boot(&f, "the supervisor container: the child ended");
    f.fake
        .fail_next("RevertActor", Status::unavailable("no connection"));
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.message(),
        "actor s1 runs with no child in a container; an agent reported: the supervisor container: the child ended; RevertActor failed: no connection"
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test(start_paused = true)]
async fn a_start_that_the_gateway_cancels_ends_its_ticket() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // What an agent gets while the resume runs.
    let (tickets, got) = (f.tickets.clone(), Arc::new(Mutex::new(None)));
    f.fake.before("ResumeActor", {
        let got = got.clone();
        move |_| *got.lock().unwrap() = generation_of(&tickets, "s1")
    });
    f.fake.hang_next_resume();
    // The gateway's deadline drops the call.
    tokio::time::timeout(Duration::from_secs(5), f.start("s1", "generation-2"))
        .await
        .unwrap_err();
    assert!(got.lock().unwrap().is_some());
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test(start_paused = true)]
async fn a_second_start_of_an_actor_fails_while_the_first_is_under_way() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.hang_next_resume();
    let first = f.start("s1", "generation-2");
    tokio::pin!(first);
    // The first start waits in its resume.
    tokio::time::timeout(Duration::from_secs(5), &mut first)
        .await
        .unwrap_err();
    f.fake.take_calls();

    let err = f.start("s1", "generation-3").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(err.message(), "another start of actor s1 is under way");
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1"]
    );
    // The agents of the boot get the launch of the first start.
    let generation = generation_of(&f.tickets, "s1").unwrap();
    assert!(generation.starts_with("generation-2-"), "{generation}");
}

#[tokio::test]
async fn a_running_sandbox_whose_agent_reports_no_child_is_not_ready_until_its_next_start() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let generation = f.took_one("generation-1");
    let report = {
        let tickets = f.tickets.clone();
        move || {
            let text = "the supervisor container: the child ended".to_string();
            let reported = tickets.report("s1", "uid-1", Some(&generation), text);
            assert_ne!(reported, Reported::OtherActor);
        }
    };
    report();
    let get = || async {
        let request = GetSandboxRequest {
            sandbox_id: "s1".to_string(),
            ..Default::default()
        };
        let got = f.driver.get_sandbox(Request::new(request)).await.unwrap();
        got.into_inner().sandbox.unwrap()
    };
    let failed = get().await;
    assert!(has(&failed, "Ready", "False"), "{failed:?}");
    let message = &failed.status.as_ref().unwrap().conditions[0].message;
    assert!(
        message.contains("the supervisor container: the child ended"),
        "{message}"
    );

    f.stop("s1").await.unwrap();
    // The agent of the boot before the stop says it again, late.
    f.fake.before("ResumeActor", move |_| report());
    f.start("s1", "generation-2").await.unwrap();
    assert!(has(&get().await, "Ready", "True"));
}

#[tokio::test]
async fn start_without_the_sandbox_or_its_launch_authentication_calls_nothing() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    for request in [
        StartSandboxRequest {
            sandbox_id: "s1".to_string(),
            launch_authentication: launch_authentication("generation-2"),
            sandbox: None,
            ..Default::default()
        },
        StartSandboxRequest {
            sandbox_id: "s1".to_string(),
            launch_authentication: Vec::new(),
            sandbox: Some(sandbox("s1")),
            ..Default::default()
        },
    ] {
        let err = f
            .driver
            .start_sandbox(Request::new(request))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition);
    }
    assert!(f.fake.take_calls().is_empty());
}

#[tokio::test]
async fn delete_removes_the_actor_and_the_report() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    let reported = f
        .tickets
        .report("s1", "uid-1", None, "no child".to_string());
    assert_eq!(reported, Reported::First);
    f.fake.take_calls();
    let mut notices = f.driver.notices.subscribe();

    assert!(f.delete("s1").await.unwrap());
    assert_eq!(f.fake.take_calls(), ["DeleteActor s1"]);
    assert!(matches!(notices.try_recv(), Ok(Notice::Deleting(id)) if id == "s1"));
    assert_eq!(f.state("s1"), None);
    assert_eq!(f.tickets.failed("s1", "uid-1"), None);
    assert!(!f.driver.registry.holds("s1"));

    assert!(!f.delete("s1").await.unwrap(), "the actor is gone");
}

#[tokio::test]
async fn a_failed_delete_names_the_sandbox_to_the_watch_loops_and_keeps_its_entry() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut notices = f.driver.notices.subscribe();
    f.fake
        .fail_next("DeleteActor", Status::unavailable("no connection"));
    let err = f.delete("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert!(matches!(notices.try_recv(), Ok(Notice::Deleting(id)) if id == "s1"));
    assert!(f.driver.registry.holds("s1"));
}

#[tokio::test]
async fn reap_orphans_drops_the_entry_of_an_actor_that_is_gone() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.create("s2").await.unwrap();
    // s2 goes away with no delete through the driver.
    substrate::ActorWriter::delete_actor(
        &*f.fake,
        ateapi::DeleteActorRequest {
            actor: Some(ateapi::ObjectRef {
                atespace: config().substrate.atespace,
                name: "s2".to_string(),
            }),
            options: None,
        },
    )
    .await
    .unwrap();

    f.fake
        .fail_next("ListActors", Status::unavailable("no connection"));
    f.driver.reap_orphans().await.unwrap_err();
    assert!(f.driver.registry.holds("s2"), "a failed list drops nothing");

    assert_eq!(f.driver.reap_orphans().await.unwrap(), 1);
    let names = f.driver.registry.names();
    assert_eq!(names.keys().collect::<Vec<_>>(), ["s1"]);
}

#[tokio::test]
async fn list_and_get_report_the_drivers_actors_under_the_gateways_names() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake
        .add_actor("foreign", "another-template", ActorState::Running);

    let listed = f
        .driver
        .list_sandboxes(Request::new(ListSandboxesRequest::default()))
        .await
        .unwrap()
        .into_inner()
        .sandboxes;
    let ids: Vec<(&str, &str)> = listed
        .iter()
        .map(|s| (s.id.as_str(), s.name.as_str()))
        .collect();
    assert_eq!(ids, [("s1", "name-of-s1")]);
    assert!(has(&listed[0], "Ready", "True"));

    let get = |id: &str| {
        f.driver.get_sandbox(Request::new(GetSandboxRequest {
            sandbox_id: id.to_string(),
            ..Default::default()
        }))
    };
    let got = get("s1").await.unwrap().into_inner().sandbox.unwrap();
    assert_eq!(got, listed[0]);
    let err = get("missing").await.unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert_eq!(err.message(), "sandbox missing not found");
}

#[tokio::test]
async fn list_walks_every_page_and_scopes_the_atespace() {
    let actor = |name: &str| ateapi::Actor {
        metadata: Some(ateapi::ResourceMetadata {
            name: name.to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let page = |actors: Vec<ateapi::Actor>, next: &str| ateapi::ListActorsResponse {
        actors,
        next_page_token: next.to_string(),
    };
    let fake = FakeControl::default();
    // An empty page with a continuation token is legal.
    fake.set_pages(vec![
        page(vec![actor("a")], "p2"),
        page(vec![], "p3"),
        page(vec![actor("b")], ""),
    ]);

    let actors = substrate::list_atespace_actors(&fake, "ws").await.unwrap();
    let names: Vec<&str> = actors
        .iter()
        .map(|a| a.metadata.as_ref().unwrap().name.as_str())
        .collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(
        fake.take_calls(),
        [
            "ListActors ws 1000 \"\"",
            "ListActors ws 1000 \"p2\"",
            "ListActors ws 1000 \"p3\"",
        ]
    );
}

#[tokio::test]
async fn ensure_workspace_creates_the_atespace_only_when_it_is_missing() {
    let f = fixture();
    let ensure = || {
        f.driver
            .ensure_workspace(Request::new(EnsureWorkspaceRequest::default()))
    };
    let atespace = config().substrate.atespace;
    ensure().await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        [
            format!("GetAtespace {atespace}"),
            format!("CreateAtespace {atespace}")
        ]
    );
    ensure().await.unwrap();
    assert_eq!(f.fake.take_calls(), [format!("GetAtespace {atespace}")]);
}

#[tokio::test(start_paused = true)]
async fn watch_reports_a_new_a_changed_and_a_deleted_sandbox_of_the_driver() {
    let f = fixture();
    f.fake
        .add_actor("foreign", "another-template", ActorState::Running);
    let mut events = f.watch().await;

    f.create("s1").await.unwrap();
    let created = next_sandbox(&mut events).await;
    assert_eq!(
        (created.id.as_str(), created.name.as_str()),
        ("s1", "name-of-s1")
    );
    assert!(has(&created, "Ready", "True"));
    // No event while the actor does not change.
    let quiet = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
    assert!(quiet.is_err(), "{quiet:?}");

    f.stop("s1").await.unwrap();
    let stopped = next_sandbox(&mut events).await;
    assert!(has(&stopped, "Suspended", "True") && !has(&stopped, "Ready", "True"));

    f.delete("s1").await.unwrap();
    assert!(matches!(
        next(&mut events).await,
        Payload::Deleted(deleted) if deleted.sandbox_id == "s1"
    ));
}

#[tokio::test(start_paused = true)]
async fn watch_reports_a_start_that_waits_for_room_and_a_lost_claim() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    let mut events = f.watch().await;
    f.fake.fail_next("ResumeActor", no_room());
    f.fake.fail_next("ResumeActor", lost_claim());
    f.start("s1", "generation-2").await.unwrap();

    let mut platform = Vec::new();
    while platform.len() < 2 {
        if let Payload::PlatformEvent(of) = next(&mut events).await {
            let event = of.event.unwrap();
            assert!(event.event_time.is_some());
            assert_eq!(
                (of.sandbox_id.as_str(), event.source.as_str()),
                ("s1", "substrate")
            );
            platform.push((event.reason, event.message));
        }
    }
    assert_eq!(
        platform,
        [
            (
                "WaitingForRoom".to_string(),
                "no worker has room for the actor; the start waits up to 120 s".to_string()
            ),
            (
                "ClaimLost".to_string(),
                "concurrent update conflict, please retry: persistence: version conflict"
                    .to_string()
            ),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn watch_reports_a_sandbox_that_started_and_stopped_between_two_polls() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    let mut events = f.watch().await;
    let stopped = next_sandbox(&mut events).await;
    assert!(has(&stopped, "Suspended", "True"));

    // Both between two polls. After a suspend from the Substrate side the
    // gateway, which saw the supervisor come and go, shows Provisioning
    // until the driver says what the sandbox is.
    f.start("s1", "generation-2").await.unwrap();
    f.stop("s1").await.unwrap();
    assert_eq!(next_sandbox(&mut events).await, stopped);
}

#[tokio::test(start_paused = true)]
async fn watch_reports_the_delete_of_a_sandbox_that_no_poll_saw() {
    let f = fixture();
    let mut events = f.watch().await;
    f.create("s1").await.unwrap();
    assert_eq!(next_sandbox(&mut events).await.id, "s1");

    // Both between two polls.
    f.create("s2").await.unwrap();
    f.delete("s2").await.unwrap();
    assert!(matches!(
        next(&mut events).await,
        Payload::Deleted(deleted) if deleted.sandbox_id == "s2"
    ));
}

#[tokio::test(start_paused = true)]
async fn watch_reports_a_delete_that_ends_before_its_first_poll() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut events = f.watch().await;
    f.delete("s1").await.unwrap();
    assert!(matches!(
        next(&mut events).await,
        Payload::Deleted(deleted) if deleted.sandbox_id == "s1"
    ));
}

#[tokio::test(start_paused = true)]
async fn close_watches_ends_the_open_watch_and_a_later_one() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut events = f.watch().await;
    next_sandbox(&mut events).await;

    f.driver.close_watches();

    for mut events in [events, f.watch().await] {
        let ended = async { while events.next().await.is_some() {} };
        tokio::time::timeout(Duration::from_secs(60), ended)
            .await
            .expect("the watch did not end");
    }
}

#[tokio::test(start_paused = true)]
async fn watch_reports_what_substrate_does_with_an_actor_and_sends_no_call() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut events = f.watch().await;
    assert!(has(&next_sandbox(&mut events).await, "Ready", "True"));

    // An operator's suspend is a stop.
    let request = ateapi::SuspendActorRequest {
        actor: Some(ateapi::ObjectRef {
            atespace: config().substrate.atespace,
            name: "s1".to_string(),
        }),
        options: None,
    };
    substrate::ActorWriter::suspend_actor(&*f.fake, request)
        .await
        .unwrap();
    f.fake.take_calls();
    let stopped = next_sandbox(&mut events).await;
    assert!(has(&stopped, "Suspended", "True") && !has(&stopped, "Ready", "True"));

    // An operator's resume: no agent gets a launch, and Substrate's probe
    // ends the resume.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    let resuming = next_sandbox(&mut events).await;
    assert!(!has(&resuming, "Suspended", "True") && !has(&resuming, "Ready", "True"));
    f.fake.set_actor_state("s1", ActorState::Crashed);
    let crashed = next_sandbox(&mut events).await;
    let message = &crashed.status.as_ref().unwrap().conditions[0].message;
    assert!(message.contains(CRASH_MESSAGE), "{message}");

    let calls = f.fake.take_calls();
    assert!(
        calls.iter().all(|call| call.starts_with("ListActors ")),
        "{calls:?}"
    );
}
