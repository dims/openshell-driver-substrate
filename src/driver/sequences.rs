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

mod create;
mod delete;
mod recover;
mod start;
mod stop;
mod watch;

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
            let (tickets, took) = (tickets.clone(), took.clone());
            async move {
                if let Some(generation) = agents(&tickets, &name, &uid) {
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

/// Substrate's answer to a resume that lost each claim of a worker.
fn lost_claim() -> Status {
    Status::aborted("concurrent update conflict, please retry: persistence: version conflict")
}

/// Substrate's answer to a resume while each worker has an actor.
fn no_room() -> Status {
    Status::resource_exhausted("no worker has room for the actor")
}
