// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The `ComputeDriver` service: each call of the gateway as `ateapi.Control`
//! calls. Which calls a start and a stop send is in `lifecycle`.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use openshell_core::proto::compute::v1::{
    AuthenticateSandboxRequest, AuthenticateSandboxResponse, CpuResourceCapabilities,
    CreateSandboxRequest, CreateSandboxResponse, DeleteSandboxRequest, DeleteSandboxResponse,
    DeleteWorkspaceRequest, DeleteWorkspaceResponse, DriverSandbox, EnsureWorkspaceRequest,
    EnsureWorkspaceResponse, GetCapabilitiesRequest, GetCapabilitiesResponse, GetSandboxRequest,
    GetSandboxResponse, ListSandboxesRequest, ListSandboxesResponse, MemoryResourceCapabilities,
    ResourceCapabilities, StartSandboxRequest, StartSandboxResponse, StopSandboxRequest,
    StopSandboxResponse, SuspendSandboxRequest, SuspendSandboxResponse,
    ValidateSandboxCreateRequest, ValidateSandboxCreateResponse, WatchSandboxesRequest,
    compute_driver_server::ComputeDriver,
};
use tonic::{Request, Response, Status};
use wire::SecretKey;

use crate::conditions::actor_to_driver_sandbox;
use crate::config::Config;
use crate::launches::{Launches, Seen, Since, Stop};
use crate::plan::{self, Launch};
use crate::substrate::ActorWriter;
use crate::tickets::{End, NoStart, Tickets};
use crate::{ateapi, lifecycle, registry, shape, watch};

mod stop;

pub(crate) const DRIVER_NAME: &str = "substrate";

/// In Substrate's `ABORTED` for a resume that lost each claim of a worker to
/// another actor (`assignWorker` in
/// `cmd/ateapi/internal/controlapi/workflow_resume.go`). Its `ABORTED` for a
/// guard that does not match or for a held lease has other text, and a second
/// call gets the same answer.
const LOST_CLAIM: &str = "concurrent update conflict";

/// How many resumes of one actor in a row may lose the claim of a worker.
const LOST_CLAIM_TRIES: u32 = 4;

/// Substrate's `RESOURCE_EXHAUSTED` for a resume while each worker has an
/// actor (`errNoWorkerRoom` in `workflow_resume.go`).
const NO_ROOM: &str = "no worker has room for the actor";

/// How many times a Get and a List read Substrate for an answer whose
/// records of the registry are the same before and after the read.
const MOMENT_READS: u32 = 3;

/// How long a start waits for a worker with room. One is free again when
/// another sandbox stops or is deleted.
const START_ROOM_WAIT: Duration = Duration::from_secs(120);

/// The time between two resumes of a start that waits for room.
const ROOM_POLL: Duration = Duration::from_secs(2);

/// Driver entry point.
#[derive(Clone)]
pub struct SubstrateComputeDriver {
    config: Arc<Config>,
    /// What each launch has of the gateway's host.
    gateway: Arc<plan::Gateway>,
    /// The driver's key. Each template names its public half and holds
    /// the keys of the agents, which are made from it.
    key: SecretKey,
    control: Arc<dyn ActorWriter>,
    /// The launch of each start under way, where the endpoint of the agents
    /// reads it.
    tickets: Arc<Tickets>,
    /// The gateway's name for each sandbox, and the launch of its boot.
    registry: Arc<registry::Registry>,
    /// The instance of each sandbox in the supervisor pool.
    launches: Arc<Launches>,
    /// For the watch loops: the sandboxes `delete_sandbox` was asked to
    /// delete, and the platform events of a resume.
    notices: watch::Notices,
    /// True from `close_watches` on.
    closing: tokio::sync::watch::Sender<bool>,
}

impl std::fmt::Debug for SubstrateComputeDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubstrateComputeDriver")
            .field("config", &self.config)
            .finish()
    }
}

impl SubstrateComputeDriver {
    #[must_use]
    pub fn new(
        config: Config,
        gateway: plan::Gateway,
        key: SecretKey,
        control: Arc<dyn ActorWriter>,
        launches: Arc<Launches>,
    ) -> Self {
        Self {
            config: Arc::new(config),
            gateway: Arc::new(gateway),
            key,
            control,
            tickets: launches.tickets.clone(),
            registry: launches.registry.clone(),
            notices: launches.notices.clone(),
            launches,
            closing: tokio::sync::watch::channel(false).0,
        }
    }

    /// Ends every watch stream, for a server that drains its calls: a watch
    /// stream ends only with its client, and the drain waits for it.
    pub fn close_watches(&self) {
        self.closing.send_replace(true);
    }

    /// The launch of a start of `sandbox` in the actor as `read` has it.
    fn plan(
        &self,
        read: &ateapi::Actor,
        sandbox: &DriverSandbox,
        launch_authentication: &[u8],
    ) -> Result<Launch, Status> {
        let uid = read.metadata.as_ref().map_or("", |m| m.uid.as_str());
        let workload = self.config.workload;
        plan::launch(sandbox, launch_authentication, &self.gateway, workload, uid)
            .map_err(Status::failed_precondition)
    }

    /// The calls of `lifecycle::start` for the actor as `read` has it. The
    /// agent of the actor gets `launch` at the boot of the resume: its
    /// first question puts the instance of the sandbox into the supervisor
    /// pool. `ResumeActor` returns when the agent runs the sandbox, or when
    /// it reported that the container has no child. A start with a report
    /// fails, and the driver reverts the boot that its resume made
    /// (`Launches::revert_owed`): the actor then holds no worker. A start
    /// whose launch the agent did not take fails too. A failure carries
    /// what the agent reported. The resume waits `room` for a worker with
    /// room. The record of a launch that the agent took names the
    /// activation of the boot that the resume made (`activation`), also
    /// when the start fails with a report. A start that worked leaves the
    /// entry with no cause and no explicit stop (`Launches::replaced`).
    ///
    /// A start that failed ends the launch of its own boot only, which has
    /// the route of `launch`. After a resume that failed, one read of the
    /// actor says if that boot is over (`Launches::start_failed`).
    ///
    /// The calls before the resume end the boot before this start. Its
    /// launch is `stopping` before them, and the pool stops its instance
    /// after them. `stop_ended` says what the launch is when one of them
    /// fails.
    ///
    /// `seen` is `Launches::seen` from before `read`. A start gets no ticket
    /// for `Since::Changed`. For `Since::Same`, `read` is no older than the
    /// launch that the start ends or takes the place of. For `Since::Over`
    /// that launch is `retired`, and `read` shows its actor with no boot.
    ///
    /// The call asked the CA of the agents before its reads
    /// (`Launches::can_launch`). The start asks again, and ends no boot for
    /// a CA that signs nothing since then.
    async fn start(
        &self,
        actor: &ateapi::ObjectRef,
        read: &ateapi::Actor,
        seen: &Seen,
        launch: Launch,
        room: Duration,
    ) -> Result<(), Status> {
        let name = &actor.name;
        let uid = uid_of(read);
        let (route, generation) = (launch.route.clone(), launch.generation.clone());
        self.launches.can_launch()?;
        // Only the task of that resume sends a call for the actor, until a
        // read shows the resume over: this start gets no ticket.
        if self.launches.ends_resume(name) {
            return Err(Status::unavailable(format!(
                "the driver ends a start of actor {name} that a restart of the driver cut: try again"
            )));
        }
        let still = || self.launches.since(name, seen, read) != Since::Changed;
        let start = self
            .tickets
            .put(name, uid, launch, still)
            .map_err(|no| match no {
                NoStart::Busy => {
                    Status::aborted(format!("another start of actor {name} is under way"))
                }
                NoStart::Stale => launch_changed(name),
            })?;
        let state = state_of(read);
        let calls = lifecycle::start(state);
        let (before, resume) = calls.split_at(calls.len() - 1);
        // A suspended actor has no boot. A resuming one goes on with its
        // boot, and the launch of this start takes the place of its launch.
        if !before.is_empty() || state == ateapi::ActorState::Suspended {
            let stop = self.stopping(name, read, seen)?;
            let ended = self.send_stop(&stop, actor, read, before).await;
            self.stop_ended(stop, actor, ended, "a new start").await?;
        }
        start.arm();
        let resumed = self.send(actor, read, resume, room).await;
        let answer = match resumed {
            Ok(answer) => answer.unwrap_or_default(),
            Err(status) => {
                let after = self.read(actor).await;
                self.launches
                    .start_failed(name, uid, &route, after.as_ref());
                return Err(match self.tickets.failed(name, uid) {
                    Some(report) => Status::new(
                        status.code(),
                        format!("{}; an agent reported: {report}", status.message()),
                    ),
                    None => status,
                });
            }
        };
        // The record of a launch that the agent took names its boot, also
        // when that agent reported after it. A start that worked replaces
        // the cause of an earlier boot.
        let taken = |worked: bool| {
            match activation(&answer, uid) {
                Ok(activation) => self.bind(name, uid, &route, &generation, activation),
                Err(why) => {
                    tracing::warn!(
                        actor = name,
                        why,
                        "the launch of a start names no activation"
                    );
                }
            }
            if worked {
                self.launches.replaced(name, uid, &route, &generation);
            }
        };
        // The end of the start decides one time: a manifest or a report
        // of an agent after it is not the one of this start.
        let report = match start.end(taken) {
            End::Closed => return Ok(()),
            // The resume was no boot, or the agent of the boot has the
            // launch of an earlier start.
            End::NotTaken => {
                tracing::warn!(actor = name, "no agent took the launch of a start");
                return Err(Status::unavailable(format!(
                    "actor {name} runs, and its agent did not take the launch of this start"
                )));
            }
            End::Failed(report) => report,
        };
        // The driver reverts the boot that this resume made, and no other
        // boot of the actor.
        let reverted = match activation(&answer, uid) {
            Ok(activation) => {
                let launches = &self.launches;
                let owed = launches.revert_owed(name, uid, &route, &generation, activation);
                owed.await
            }
            Err(why) => Err(why.to_string()),
        };
        self.launches
            .retire_launch(name, &route, "the start failed");
        Err(Status::failed_precondition(match reverted {
            Ok(true) => format!(
                "actor {name} had no child in a container, and that boot is over; an agent reported: {report}"
            ),
            Ok(false) => format!(
                "actor {name} runs with no child in a container; an agent reported: {report}; the driver did not revert it, and tries again"
            ),
            Err(why) => format!(
                "actor {name} runs with no child in a container; an agent reported: {report}; the driver reverts no boot: {why}"
            ),
        }))
    }

    /// The record of the launch `(uid, route, generation)` of a start
    /// names `activation`, the boot that the resume of the start made. A
    /// record that names an activation keeps it. After a write that
    /// failed, the start goes on, and this driver has no activation for
    /// the launch. The file of the record can name it: the write renames
    /// the file before it syncs the directory.
    fn bind(&self, actor: &str, uid: &str, route: &str, generation: &str, activation: &str) {
        let bound = self
            .registry
            .bind_activation(actor, uid, route, generation, activation);
        match bound {
            Ok(Some(_)) => {}
            Ok(None) => tracing::warn!(
                actor,
                "the registry has another launch than the one of the start, or that launch names an activation"
            ),
            Err(err) => {
                tracing::warn!(actor, %err, "the driver has no activation for a launch: its write failed");
            }
        }
    }

    async fn read(&self, actor: &ateapi::ObjectRef) -> Result<ateapi::Actor, Status> {
        self.control
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor.clone()),
            })
            .await
    }

    /// `Launches::stopping`, for a start that took `seen` before its read
    /// `read` of the actor.
    fn stopping(&self, actor: &str, read: &ateapi::Actor, seen: &Seen) -> Result<Stop, Status> {
        let stop = self.launches.stopping(actor, read, seen, false);
        stop.map_err(|e| registry_error(actor, &e))?
            .ok_or_else(|| launch_changed(actor))
    }

    /// Send `calls` for the actor as `read` has it. Each call names the uid
    /// of the read, so it cannot reach a later actor of the name. A suspend
    /// and a revert name the version too, and Substrate refuses one for an
    /// actor that changed after the read: SuspendActor would end a later
    /// boot, and RevertActor on an actor that runs again discards its
    /// state. A suspend ends with the snapshot in durable storage. A resume
    /// waits `room` for a worker with room, and this returns its answer.
    async fn send(
        &self,
        actor: &ateapi::ObjectRef,
        read: &ateapi::Actor,
        calls: &[lifecycle::Call],
        room: Duration,
    ) -> Result<Option<ateapi::ResumeActorResponse>, Status> {
        let metadata = read.metadata.clone().unwrap_or_default();
        let mut resumed = None;
        for call in calls {
            match call {
                lifecycle::Call::Resume => {
                    resumed = Some(self.resume(actor, &metadata.uid, room).await?);
                }
                lifecycle::Call::Suspend => {
                    self.control
                        .suspend_actor(ateapi::SuspendActorRequest {
                            actor: Some(actor.clone()),
                            options: Some(ateapi::SuspendOptions {
                                mode: ateapi::DurabilityMode::Synchronous as i32,
                                version: metadata.version,
                                uid: metadata.uid.clone(),
                            }),
                        })
                        .await?;
                }
                lifecycle::Call::Revert => {
                    self.control
                        .revert_actor(ateapi::RevertActorRequest {
                            actor: Some(actor.clone()),
                            options: Some(ateapi::revert_actor_request::Options {
                                version: metadata.version,
                                uid: metadata.uid.clone(),
                            }),
                        })
                        .await?;
                }
            }
        }
        Ok(resumed)
    }

    /// `ResumeActor` for the actor of `uid`. A resume that lost each claim
    /// of a worker goes again at once: Substrate waited between its claims.
    /// One that found no worker with room goes again each `ROOM_POLL`, until
    /// `room` passed.
    async fn resume(
        &self,
        actor: &ateapi::ObjectRef,
        uid: &str,
        room: Duration,
    ) -> Result<ateapi::ResumeActorResponse, Status> {
        let began = tokio::time::Instant::now();
        let (mut lost, mut full) = (0, 0);
        loop {
            let result = self
                .control
                .resume_actor(ateapi::ResumeActorRequest {
                    actor: Some(actor.clone()),
                    options: Some(ateapi::resume_actor_request::Options {
                        uid: uid.to_string(),
                        ..Default::default()
                    }),
                })
                .await;
            match result {
                Err(status)
                    if status.code() == tonic::Code::Aborted
                        && status.message().contains(LOST_CLAIM) =>
                {
                    lost += 1;
                    tracing::warn!(
                        actor = actor.name,
                        lost,
                        "a resume lost the claim of a worker"
                    );
                    if lost == LOST_CLAIM_TRIES {
                        return Err(Status::aborted(format!(
                            "{}; {lost} resumes lost the claim of a worker",
                            status.message()
                        )));
                    }
                    let message = status.message().to_string();
                    self.notices
                        .event(&actor.name, "Normal", "ClaimLost", message);
                }
                Err(status)
                    if status.code() == tonic::Code::ResourceExhausted
                        && status.message().contains(NO_ROOM)
                        && !room.is_zero() =>
                {
                    full += 1;
                    if began.elapsed() >= room {
                        return Err(Status::resource_exhausted(format!(
                            "{}; waited {} s in {full} resumes",
                            status.message(),
                            room.as_secs()
                        )));
                    }
                    if full == 1 {
                        tracing::info!(actor = actor.name, "a start waits for a worker with room");
                        let message = format!(
                            "{}; the start waits up to {} s",
                            status.message(),
                            room.as_secs()
                        );
                        self.notices
                            .event(&actor.name, "Normal", "WaitingForRoom", message);
                    }
                    lost = 0;
                    tokio::time::sleep(ROOM_POLL).await;
                }
                result => return result,
            }
        }
    }

    /// Create `template` under `name` when it is not there.
    async fn ensure_template(
        &self,
        name: &str,
        mut template: ateapi::ActorTemplate,
    ) -> Result<(), Status> {
        let atespace = &self.config.substrate.atespace;
        template.metadata = Some(ateapi::ResourceMetadata {
            atespace: atespace.clone(),
            name: name.to_string(),
            ..Default::default()
        });
        match self
            .control
            .create_actor_template(ateapi::CreateActorTemplateRequest {
                actor_template: Some(template),
            })
            .await
        {
            Ok(()) => Ok(()),
            // Same name means the same inputs.
            Err(status) if status.code() == tonic::Code::AlreadyExists => Ok(()),
            // The server's code stands: InvalidArgument and PermissionDenied
            // are not transient.
            Err(source) => Err(Status::new(
                source.code(),
                format!(
                    "Substrate RPC failed while managing ActorTemplate {atespace}/{name}: {source}"
                ),
            )),
        }
    }

    /// The uid that a delete names for a sandbox whose entry names no
    /// actor, or that has no entry: no create of the sandbox got the
    /// answer of `CreateActor`. One read says which actor the name has.
    /// None when the name has no actor, and for an actor of a template
    /// that is not of this driver, which stays.
    async fn unbound(&self, actor: &ateapi::ObjectRef) -> Result<Option<String>, Status> {
        let request = ateapi::GetActorRequest {
            actor: Some(actor.clone()),
        };
        let read = match self.control.get_actor(request).await {
            Ok(read) => read,
            Err(status) if status.code() == tonic::Code::NotFound => return Ok(None),
            Err(status) => return Err(status),
        };
        let template = read.actor_template.as_ref();
        let ours = template.is_some_and(|template| shape::is_ours(&template.name));
        Ok(ours.then(|| read.metadata.unwrap_or_default().uid))
    }

    /// Ok when `read`, the actor that the name has, is the actor of the
    /// sandbox of `actor` with the template `template`: the answer of a
    /// create for each read that returned Ok. A read that names another
    /// uid than the entry proves a later actor of the name: the boot of
    /// the actor of the entry is over (`is_of`), also for a later actor of
    /// another template. A read with no uid, and the uid of the entry with
    /// another template, prove nothing.
    fn is_sandbox_of(
        &self,
        actor: &str,
        template: &str,
        read: &ateapi::Actor,
    ) -> Result<(), Status> {
        let view = self.registry.view(actor).unwrap_or_default();
        let uid = uid_of(read);
        let later = if uid.is_empty() {
            Ok(())
        } else {
            self.is_of(actor, &view, uid)
        };
        // An actor of another template is somebody else's.
        let existing = read.actor_template.as_ref().map_or("", |t| t.name.as_str());
        if existing != template {
            return Err(Status::already_exists(format!(
                "actor {actor} exists with template {existing}, not {template}"
            )));
        }
        // For an actor that was there, the same template is no proof.
        if view.uid().is_none() {
            return Err(Status::failed_precondition(format!(
                "the actor {actor} exists, and no create of the sandbox got it from Substrate: delete the sandbox and create it again"
            )));
        }
        if uid.is_empty() {
            return Err(Status::unavailable(format!(
                "a read of actor {actor} names no uid: the create sends no call for it"
            )));
        }
        later
    }

    /// Drop the registry entries of actors that no longer exist: a delete
    /// the driver did not see through, or a cluster rebuilt under the same
    /// state directory. `live` has the names of the actors of this driver.
    /// The pool gets the withdrawal of the route of each before the first
    /// record goes: a removal can take a file away and then fail, and no
    /// record would name the route. Then each record goes on its own. The
    /// launch of a record that stays is `retired` in this process
    /// (`Registry::fence`). The number of actors dropped, or the first
    /// error when a record stays.
    pub fn reap_orphans(&self, live: &HashSet<String>) -> Result<usize, Status> {
        let orphans = self.registry.orphans(live);
        for (_, launch) in &orphans {
            let live = launch
                .as_ref()
                .filter(|launch| launch.state != registry::LaunchState::Retired);
            if let Some(launch) = live {
                self.launches.withdraw(&launch.route, "the actor is gone");
            }
        }
        let mut stays = None;
        for (actor, _) in &orphans {
            if let Err(e) = self.registry.remove(actor) {
                // The actor is gone, and the entry is in the map still: its
                // boot is over in this process. The front gets Gone for
                // the route, and `Launches::recover` watches no boot of it.
                self.registry.fence(actor);
                stays.get_or_insert(registry_error(actor, &e));
            }
        }
        stays.map_or(Ok(orphans.len()), Err)
    }

    /// What the driver does with its records when it starts. `live` has the
    /// names of its actors, from the list of that start
    /// (`startup::live_actors`). The pool gets the withdrawal of each
    /// `retired` route before `reap_orphans` removes a record, and
    /// `Launches::recover` is for the launches that stay.
    pub fn recover(&self, live: &HashSet<String>) {
        self.launches.withdraw_retired();
        match self.reap_orphans(live) {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                count = n,
                "removed the state of actors that no longer exist"
            ),
            Err(status) => {
                tracing::warn!(%status, "a record of an actor that no longer exists stays: its boot is over in this process, the pool has the withdrawal of its route, and the next start removes the record");
            }
        }
        self.launches.recover();
    }
}

fn registry_error(actor: &str, e: &std::io::Error) -> Status {
    let text = format!("registry entry of {actor}: {e}");
    // The registry refuses an actor name that is no file name.
    if e.kind() == std::io::ErrorKind::InvalidInput {
        Status::invalid_argument(text)
    } else {
        Status::internal(text)
    }
}

fn state_of(actor: &ateapi::Actor) -> ateapi::ActorState {
    actor.status.as_ref().map(|s| s.state()).unwrap_or_default()
}

fn uid_of(actor: &ateapi::Actor) -> &str {
    actor.metadata.as_ref().map_or("", |m| m.uid.as_str())
}

/// The activation of the boot that the resume with `answer` made for the
/// actor of `uid`, or why the answer names none. `resumed = false` proves
/// only that the call found the actor RUNNING. The answer does not say
/// which call made that boot, so the driver binds none.
fn activation<'a>(
    answer: &'a ateapi::ResumeActorResponse,
    uid: &str,
) -> Result<&'a str, &'static str> {
    if !answer.resumed {
        return Err("the resume made no boot");
    }
    let Some(actor) = answer.actor.as_ref().filter(|actor| uid_of(actor) == uid) else {
        return Err("the answer of the resume is of another actor");
    };
    if state_of(actor) != ateapi::ActorState::Running {
        return Err("the actor of the answer of the resume does not run");
    }
    let worker = actor
        .status
        .as_ref()
        .and_then(|s| s.worker_assignment.as_ref());
    match worker.map(|worker| worker.actor_activation_uid.as_str()) {
        Some(activation) if !activation.is_empty() => Ok(activation),
        _ => Err("the answer of the resume names no activation"),
    }
}

/// The boot of `actor` is not the one that the call saw before its read
/// (`Since::Changed`): from then on the call changes no record of the
/// registry and sends no call.
fn launch_changed(actor: &str) -> Status {
    Status::aborted(format!(
        "a launch of actor {actor} began or ended during this call"
    ))
}

/// The registry changed during each read of a Get or a List: the answer
/// would show a state of Substrate beside records of another moment.
fn records_changed() -> Status {
    Status::unavailable(format!(
        "the records of the driver changed during each of {MOMENT_READS} reads"
    ))
}

/// Substrate stops no actor in `state`: `lifecycle::stop_is_refused`.
fn stop_refused(actor: &str, state: ateapi::ActorState) -> Status {
    Status::failed_precondition(format!(
        "actor {actor} is {}, and Substrate stops no actor in that state",
        state.as_str_name()
    ))
}

/// Reject empty identifiers up front so every RPC method shares one "must
/// supply id or name" error. Returns the canonical name used to address
/// the Substrate actor (id wins when both are set; the driver uses the
/// same string for both).
fn require_actor_name(sandbox_id: &str, sandbox_name: &str) -> Result<String, Status> {
    if !sandbox_id.is_empty() {
        Ok(sandbox_id.to_string())
    } else if !sandbox_name.is_empty() {
        Ok(sandbox_name.to_string())
    } else {
        Err(Status::invalid_argument("sandbox_id or name is required"))
    }
}

/// A sandbox runs only on the launch its gateway signs, so a create or start
/// without launch authentication would wait in Provisioning until the
/// gateway's deadline.
fn require_launch_authentication(launch_authentication: &[u8]) -> Result<(), Status> {
    if launch_authentication.is_empty() {
        return Err(Status::failed_precondition(
            "the gateway sent no launch authentication; its launch signer must be configured",
        ));
    }
    Ok(())
}

#[tonic::async_trait]
impl ComputeDriver for SubstrateComputeDriver {
    type WatchSandboxesStream = watch::WatchStream;

    async fn authenticate_sandbox(
        &self,
        _request: Request<AuthenticateSandboxRequest>,
    ) -> Result<Response<AuthenticateSandboxResponse>, Status> {
        Err(Status::unimplemented(
            "substrate driver does not authenticate sandbox credentials",
        ))
    }

    async fn get_capabilities(
        &self,
        request: Request<GetCapabilitiesRequest>,
    ) -> Result<Response<GetCapabilitiesResponse>, Status> {
        use openshell_core::extension_protocol::{
            COMPUTE_LAUNCH_AUTHENTICATION, ExtensionFamily, extension_metadata,
            validate_gateway_metadata,
        };
        let mut extension = extension_metadata(
            ExtensionFamily::Compute,
            "openshell-driver-substrate",
            env!("CARGO_PKG_VERSION"),
            // No suspend-resume: the gateway's resume starts a new
            // generation, which restarts the workload as a start does.
            [],
        );
        // A create and a start need a launch that the gateway signed.
        extension
            .required_capabilities
            .push(COMPUTE_LAUNCH_AUTHENTICATION.to_string());
        let extension = Some(extension);
        validate_gateway_metadata(
            ExtensionFamily::Compute,
            "openshell-driver-substrate",
            extension.as_ref(),
            request.into_inner().gateway,
        )
        .map_err(|err| Status::failed_precondition(err.to_string()))?;
        Ok(Response::new(GetCapabilitiesResponse {
            // Empty marks the driver legacy and the gateway refuses to
            // activate it.
            resource_admission_policy: openshell_core::resource_admission::DriverAdmissionConfig {
                allow_driver_config: false,
                resource_admission: Default::default(),
            }
            .acknowledgement(),
            driver_name: String::from(DRIVER_NAME),
            driver_version: String::from(env!("CARGO_PKG_VERSION")),
            // Empty when the operator set none: validate_sandbox_create
            // then rejects a sandbox that names no image.
            default_image: self.config.images.default.clone().unwrap_or_default(),
            gateway_manages_lifecycle: false,
            supports_sandbox_authentication: false,
            driver_reports_runtime_readiness: false,
            // Limits go into the ActorTemplate; validate refuses a request.
            resource_capabilities: Some(ResourceCapabilities {
                cpu: Some(CpuResourceCapabilities {
                    limit_supported: true,
                }),
                memory: Some(MemoryResourceCapabilities {
                    limit_supported: true,
                }),
                gpu: None,
            }),
            rootfs_tar_staging_dir: String::new(),
            rootfs_tar_max_bytes: 0,
            extension,
        }))
    }

    async fn validate_sandbox_create(
        &self,
        request: Request<ValidateSandboxCreateRequest>,
    ) -> Result<Response<ValidateSandboxCreateResponse>, Status> {
        let sandbox = request
            .into_inner()
            .sandbox
            .ok_or_else(|| Status::invalid_argument("sandbox is required"))?;
        shape::request(&sandbox, &self.config)?;
        Ok(Response::new(ValidateSandboxCreateResponse {}))
    }

    async fn get_sandbox(
        &self,
        request: Request<GetSandboxRequest>,
    ) -> Result<Response<GetSandboxResponse>, Status> {
        let req = request.into_inner();
        let actor_name = require_actor_name(&req.sandbox_id, &req.name)?;
        let actor = ateapi::ObjectRef {
            atespace: self.config.substrate.atespace.clone(),
            name: actor_name.clone(),
        };
        for _ in 0..MOMENT_READS {
            let before = self.registry.view(&actor_name);
            let read = self.read(&actor).await;
            let view = self.registry.view(&actor_name);
            let actor = match read {
                Err(status) if status.code() != tonic::Code::NotFound => return Err(status),
                _ if view != before => continue,
                Err(_) => {
                    return Err(Status::not_found(format!("sandbox {actor_name} not found")));
                }
                Ok(actor) => actor,
            };
            let sandbox = actor_to_driver_sandbox(&actor, view.as_ref());
            return Ok(Response::new(GetSandboxResponse {
                sandbox: Some(sandbox),
            }));
        }
        Err(records_changed())
    }

    async fn list_sandboxes(
        &self,
        _request: Request<ListSandboxesRequest>,
    ) -> Result<Response<ListSandboxesResponse>, Status> {
        for _ in 0..MOMENT_READS {
            let before = self.registry.views();
            let actors =
                watch::driver_actors(&*self.control, &self.config.substrate.atespace).await?;
            let views = self.registry.views();
            // Also for a name that the list lacks: an entry came or went.
            if views != before {
                continue;
            }
            let sandboxes = actors
                .iter()
                .map(|a| {
                    let name = a.metadata.as_ref().map_or("", |m| m.name.as_str());
                    actor_to_driver_sandbox(a, views.get(name))
                })
                .collect();
            return Ok(Response::new(ListSandboxesResponse { sandboxes }));
        }
        Err(records_changed())
    }

    async fn create_sandbox(
        &self,
        request: Request<CreateSandboxRequest>,
    ) -> Result<Response<CreateSandboxResponse>, Status> {
        let sandbox = request
            .into_inner()
            .sandbox
            .ok_or_else(|| Status::invalid_argument("sandbox is required"))?;
        let request = shape::request(&sandbox, &self.config)?;
        let actor_name = require_actor_name(&sandbox.id, &sandbox.name)?;
        let launch_authentication = sandbox
            .spec
            .as_ref()
            .map(|s| s.launch_authentication.clone())
            .unwrap_or_default();
        require_launch_authentication(&launch_authentication)?;
        let turn = self.launches.turn(&actor_name).await;
        // Before the first call: the actor of a create would get no launch.
        self.launches.can_launch()?;
        let atespace = self.config.substrate.atespace.clone();

        let template = shape::template(&self.config, &self.key, &request.image, request.size);
        let template_name = shape::name(&template);
        self.ensure_template(&template_name, template).await?;

        let control = &*self.control;
        let actor_ref = ateapi::ObjectRef {
            atespace: atespace.clone(),
            name: actor_name.clone(),
        };
        // Before the actor exists: the gateway takes the name from every
        // snapshot, and a watch poll can see the actor from CreateActor on.
        self.registry
            .put(&actor_name, &sandbox.name)
            .map_err(|e| registry_error(&actor_name, &e))?;
        // A create sends CreateActor only for an entry that names no actor:
        // a delete of the sandbox finds the actor of a create whose answer
        // did not come (`unbound`). For an entry that names an actor, one
        // read says if that actor is gone: the entry is then of no actor.
        let named = self.registry.view(&actor_name);
        let mut named = named.and_then(|view| view.uid().map(str::to_string));
        if named.is_some() {
            let read = ateapi::GetActorRequest {
                actor: Some(actor_ref.clone()),
            };
            match control.get_actor(read).await {
                // The name has an actor: no CreateActor.
                Ok(read) => self.is_sandbox_of(&actor_name, &template_name, &read)?,
                Err(status) if status.code() == tonic::Code::NotFound => {
                    self.launches
                        .retire(&actor_name, "the actor of the sandbox is gone");
                    self.registry
                        .unbind(&actor_name)
                        .map_err(|e| registry_error(&actor_name, &e))?;
                    // As a delete: no report of the gone actor stays.
                    self.tickets.forget(&actor_name);
                    named = None;
                }
                Err(status) => return Err(status),
            }
        }
        let create = ateapi::CreateActorRequest {
            actor: Some(ateapi::Actor {
                metadata: Some(ateapi::ResourceMetadata {
                    atespace: atespace.clone(),
                    name: actor_name.clone(),
                    ..Default::default()
                }),
                actor_template: Some(ateapi::ObjectRef {
                    atespace: atespace.clone(),
                    name: template_name.clone(),
                }),
                ..Default::default()
            }),
        };
        let _turn = match named {
            Some(_) => turn,
            None => {
                // In a task that has the turn: a create that the gateway
                // drops keeps the turn until CreateActor answers, and the
                // entry names the actor that the call made before a delete
                // of the sandbox goes on.
                let made = tokio::spawn({
                    let (writer, registry) = (self.control.clone(), self.registry.clone());
                    let (name, actor) = (actor_name.clone(), Some(actor_ref.clone()));
                    async move {
                        let made = match writer.create_actor(create).await {
                            Ok(made) => {
                                let uid = made.metadata.unwrap_or_default().uid;
                                match registry.bind(&name, &uid) {
                                    Ok(()) => Ok(()),
                                    // No record names the new actor: it goes.
                                    Err(e) => {
                                        let lost = registry_error(&name, &e);
                                        let options = Some(ateapi::DeleteOptions {
                                            uid,
                                            ..Default::default()
                                        });
                                        let request = ateapi::DeleteActorRequest { actor, options };
                                        match writer.delete_actor(request).await {
                                            Ok(()) => Err(lost),
                                            Err(status) => Err(Status::internal(format!(
                                                "{}, and the actor that the create made stays: {}",
                                                lost.message(),
                                                status.message()
                                            ))),
                                        }
                                    }
                                }
                            }
                            Err(status) => Err(status),
                        };
                        (turn, made)
                    }
                });
                let (turn, made) = made
                    .await
                    .map_err(|e| Status::internal(format!("CreateActor of {actor_name}: {e}")))?;
                match made {
                    Ok(()) => turn,
                    // No create of the sandbox got the actor of the name:
                    // the entry names no actor, and the check below
                    // refuses it.
                    Err(status) if status.code() == tonic::Code::AlreadyExists => turn,
                    Err(status) => return Err(status),
                }
            }
        };
        let seen = self.launches.seen(&actor_name);
        // One read gives the template and the uid, so the resume is guarded
        // to the actor whose template was checked.
        let read = ateapi::GetActorRequest {
            actor: Some(actor_ref.clone()),
        };
        let actor = match control.get_actor(read).await {
            Ok(actor) => actor,
            Err(status) => {
                // The actor of the entry is gone: its boot is over. The
                // next create makes the entry one of no actor.
                if status.code() == tonic::Code::NotFound {
                    self.launches
                        .retire(&actor_name, "the actor of the sandbox is gone");
                }
                return Err(status);
            }
        };
        // The actor of the sandbox is the one that the entry names: the
        // one that this create made, else the one of an earlier create.
        self.is_sandbox_of(&actor_name, &template_name, &actor)?;
        // Before the first resume: the egress caches a missing policy.
        let rules = shape::egress_rules(&self.config);
        let policy = |metadata| ateapi::EgressPolicy {
            metadata: Some(metadata),
            rules: rules.clone(),
        };
        match control
            .create_actor_egress_policy(ateapi::CreateActorEgressPolicyRequest {
                actor: Some(actor_ref.clone()),
                egress_policy: Some(policy(ateapi::ResourceMetadata {
                    atespace: atespace.clone(),
                    name: "default".to_string(),
                    ..Default::default()
                })),
            })
            .await
        {
            Ok(()) => {}
            // A retried create: the policy of the first try gets the rules
            // of this one. An update needs the uid and the version.
            Err(status) if status.code() == tonic::Code::AlreadyExists => {
                let existing = control
                    .get_actor_egress_policy(ateapi::GetActorEgressPolicyRequest {
                        actor: Some(actor_ref.clone()),
                        name: "default".to_string(),
                    })
                    .await?;
                control
                    .update_actor_egress_policy(ateapi::UpdateActorEgressPolicyRequest {
                        actor: Some(actor_ref.clone()),
                        egress_policy: Some(policy(existing.metadata.unwrap_or_default())),
                    })
                    .await?;
            }
            Err(status) => return Err(status),
        }
        let launch = self.plan(&actor, &sandbox, &launch_authentication)?;
        // The gateway deletes a sandbox whose create failed, and a client
        // reads Substrate's text: no wait for room.
        self.start(&actor_ref, &actor, &seen, launch, Duration::ZERO)
            .await?;

        Ok(Response::new(CreateSandboxResponse::default()))
    }

    async fn start_sandbox(
        &self,
        request: Request<StartSandboxRequest>,
    ) -> Result<Response<StartSandboxResponse>, Status> {
        let req = request.into_inner();
        let actor_name = require_actor_name(&req.sandbox_id, &req.name)?;
        // A start brings the credentials of a new generation, and the
        // instance of the boot gets them. Without the spec there is no
        // launch to plan.
        let sandbox = req.sandbox.as_ref().ok_or_else(|| {
            Status::failed_precondition("the gateway sent no sandbox with the start")
        })?;
        require_launch_authentication(&req.launch_authentication)?;
        let actor_ref = ateapi::ObjectRef {
            atespace: self.config.substrate.atespace.clone(),
            name: actor_name.clone(),
        };
        let _turn = self.launches.turn(&actor_name).await;
        // Before the first call: the start would end the boot that runs for
        // a boot that gets no launch.
        self.launches.can_launch()?;
        let seen = self.launches.seen(&actor_name);
        let read = self
            .control
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor_ref.clone()),
            })
            .await?;
        // The sandbox keeps the actor that its entry names. Before the
        // policy read, the record, the ticket and each lifecycle call: a
        // start sends no call to a later actor of the name. A read with
        // no uid is no evidence, as for a stop.
        let uid = uid_of(&read);
        if uid.is_empty() {
            return Err(Status::unavailable(format!(
                "a read of actor {actor_name} names no uid: the start sends no call for it"
            )));
        }
        if let Some(view) = self.registry.view(&actor_name) {
            self.is_of(&actor_name, &view, uid)?;
        }
        // An actor of a driver before TLS keeps its plain rule and its agents.
        match self
            .control
            .get_actor_egress_policy(ateapi::GetActorEgressPolicyRequest {
                actor: Some(actor_ref.clone()),
                name: "default".to_string(),
            })
            .await
        {
            Ok(policy) if shape::plain_launch_rule(&self.config, &policy.rules) => {
                return Err(Status::failed_precondition(format!(
                    "the egress policy of actor {actor_name} sends its token to the driver with no TLS: delete the sandbox and create it again"
                )));
            }
            // With no policy the egress passes no request of the actor.
            Ok(_) => {}
            Err(status) if status.code() == tonic::Code::NotFound => {}
            Err(status) => return Err(status),
        }
        self.registry
            .put(&actor_name, &sandbox.name)
            .map_err(|e| registry_error(&actor_name, &e))?;
        let launch = self.plan(&read, sandbox, &req.launch_authentication)?;
        // The gateway sends the start of a sandbox in Starting again, with
        // the generation of the first call. The boot of that call goes on:
        // this call ends no boot and gives no launch.
        if let Some(boot) = self
            .launches
            .started(&actor_name, &read, &launch.generation)
        {
            tracing::info!(
                sandbox = %boot.sandbox_id,
                route = %boot.route,
                generation = %boot.generation,
                "the start came again: its boot goes on"
            );
            return Ok(Response::new(StartSandboxResponse::default()));
        }
        self.start(&actor_ref, &read, &seen, launch, START_ROOM_WAIT)
            .await?;
        Ok(Response::new(StartSandboxResponse::default()))
    }

    async fn stop_sandbox(
        &self,
        request: Request<StopSandboxRequest>,
    ) -> Result<Response<StopSandboxResponse>, Status> {
        let req = request.into_inner();
        let actor_name = require_actor_name(&req.sandbox_id, &req.name)?;
        let actor = ateapi::ObjectRef {
            atespace: self.config.substrate.atespace.clone(),
            name: actor_name.clone(),
        };
        let _turn = self.launches.turn(&actor_name).await;
        self.stop(&actor).await?;
        Ok(Response::new(StopSandboxResponse {}))
    }

    async fn suspend_sandbox(
        &self,
        _request: Request<SuspendSandboxRequest>,
    ) -> Result<Response<SuspendSandboxResponse>, Status> {
        Err(Status::unimplemented(
            "the substrate compute driver does not support sandbox suspend",
        ))
    }

    async fn delete_sandbox(
        &self,
        request: Request<DeleteSandboxRequest>,
    ) -> Result<Response<DeleteSandboxResponse>, Status> {
        let req = request.into_inner();
        let actor_name = require_actor_name(&req.sandbox_id, &req.name)?;
        let actor = ateapi::ObjectRef {
            atespace: self.config.substrate.atespace.clone(),
            name: actor_name.clone(),
        };
        let _turn = self.launches.turn(&actor_name).await;
        // Before the delete, so the poll that finds the actor gone already
        // knows the sandbox.
        self.notices.deleting(&actor_name);
        // The delete names the actor of the sandbox: Substrate removes no
        // later actor of the name.
        let kept = self.registry.view(&actor_name);
        let uid = match kept.and_then(|view| view.uid().map(str::to_string)) {
            Some(uid) => Some(uid),
            None => self.unbound(&actor).await?,
        };
        let deleted = match uid {
            None => false,
            // Substrate checks no empty uid.
            Some(uid) if uid.is_empty() => {
                return Err(Status::internal(format!(
                    "the actor {actor_name} has no uid that a delete can name"
                )));
            }
            Some(uid) => {
                // Substrate deletes a running or a suspended actor alike.
                // The template stays: other actors may share it.
                let options = Some(ateapi::DeleteOptions {
                    uid,
                    ..Default::default()
                });
                let request = ateapi::DeleteActorRequest {
                    actor: Some(actor),
                    options,
                };
                match self.control.delete_actor(request).await {
                    Ok(()) => true,
                    Err(status) if status.code() == tonic::Code::NotFound => false,
                    Err(other) => return Err(other),
                }
            }
        };
        // The record says which instance the pool stops, also with no
        // start under way and for an actor that was gone already.
        self.launches.retire(&actor_name, "delete");
        self.registry
            .remove(&actor_name)
            .map_err(|e| registry_error(&actor_name, &e))?;
        // After the record is gone: a report of the agent finds no launch
        // that runs. A delete that failed keeps the report for its retry.
        self.tickets.forget(&actor_name);
        Ok(Response::new(DeleteSandboxResponse { deleted }))
    }

    async fn watch_sandboxes(
        &self,
        _request: Request<WatchSandboxesRequest>,
    ) -> Result<Response<Self::WatchSandboxesStream>, Status> {
        Ok(Response::new(watch::stream(
            self.control.clone(),
            self.config.substrate.atespace.clone(),
            self.registry.clone(),
            self.launches.clone(),
            // Here and not in the watch's task: a delete can end before the
            // task runs.
            self.notices.subscribe(),
            self.closing.subscribe(),
        )))
    }

    async fn ensure_workspace(
        &self,
        _request: Request<EnsureWorkspaceRequest>,
    ) -> Result<Response<EnsureWorkspaceResponse>, Status> {
        // A token granted on the atespace alone may not create one; look first.
        match self
            .control
            .get_atespace(ateapi::GetAtespaceRequest {
                atespace: Some(ateapi::ObjectRef {
                    name: self.config.substrate.atespace.clone(),
                    ..Default::default()
                }),
            })
            .await
        {
            Ok(()) => return Ok(Response::new(EnsureWorkspaceResponse {})),
            Err(status) if status.code() == tonic::Code::NotFound => {}
            Err(status) => return Err(status),
        }
        match self
            .control
            .create_atespace(ateapi::CreateAtespaceRequest {
                atespace: Some(ateapi::Atespace {
                    metadata: Some(ateapi::ResourceMetadata {
                        name: self.config.substrate.atespace.clone(),
                        ..Default::default()
                    }),
                }),
            })
            .await
        {
            Ok(()) => {}
            Err(status) if status.code() == tonic::Code::AlreadyExists => {}
            Err(status) => return Err(status),
        }
        Ok(Response::new(EnsureWorkspaceResponse {}))
    }

    async fn delete_workspace(
        &self,
        _request: Request<DeleteWorkspaceRequest>,
    ) -> Result<Response<DeleteWorkspaceResponse>, Status> {
        // One atespace serves every workspace, so there is nothing to delete.
        Ok(Response::new(DeleteWorkspaceResponse {}))
    }
}

#[cfg(test)]
mod sequences;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::example;
    use crate::fake;
    use crate::launches::tests::pooled_with;

    /// A driver on an empty state directory and a fake Substrate; the
    /// directory lives as long as it.
    fn driver(config: Config) -> (tempfile::TempDir, SubstrateComputeDriver) {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry::Registry::open(dir.path().join("sandboxes")).unwrap();
        let control = Arc::new(fake::FakeControl::default());
        let pooled = pooled_with(
            Arc::new(registry),
            Arc::default(),
            watch::Notices::default(),
        );
        (
            dir,
            SubstrateComputeDriver::new(
                config,
                plan::Gateway::default(),
                shape::tests::key(),
                control,
                pooled.launches,
            ),
        )
    }

    #[test]
    fn require_actor_name_prefers_id_over_name() {
        assert_eq!(require_actor_name("id", "name").unwrap(), "id");
        assert_eq!(require_actor_name("", "name").unwrap(), "name");
        assert!(require_actor_name("", "").is_err());
    }

    #[test]
    fn launch_authentication_is_required() {
        assert!(require_launch_authentication(b"signed").is_ok());
        assert_eq!(
            require_launch_authentication(b"").unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
    }

    #[test]
    fn only_a_resume_that_made_the_boot_of_the_actor_names_its_activation() {
        use ateapi::ActorState::{Resuming, Running};
        let answer = |resumed, uid: &str, state, named: Option<&str>| {
            let worker_assignment = named.map(|named| ateapi::WorkerAssignment {
                actor_activation_uid: named.to_string(),
                ..Default::default()
            });
            ateapi::ResumeActorResponse {
                resumed,
                actor: Some(ateapi::Actor {
                    metadata: Some(ateapi::ResourceMetadata {
                        uid: uid.to_string(),
                        ..Default::default()
                    }),
                    status: Some(ateapi::ActorStatus {
                        state: state as i32,
                        worker_assignment,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            }
        };
        for (resumed, uid, state, named, bound) in [
            (true, "u1", Running, Some("x1"), Some("x1")),
            // The actor ran at a read of the call.
            (false, "u1", Running, Some("x1"), None),
            (true, "u2", Running, Some("x1"), None),
            (true, "u1", Resuming, Some("x1"), None),
            // The boot of an older API server.
            (true, "u1", Running, Some(""), None),
            (true, "u1", Running, None, None),
        ] {
            let answer = answer(resumed, uid, state, named);
            let case = format!("{resumed} {uid} {state:?} {named:?}");
            assert_eq!(activation(&answer, "u1").ok(), bound, "{case}");
        }
        let no_actor = ateapi::ResumeActorResponse {
            resumed: true,
            actor: None,
        };
        assert!(activation(&no_actor, "").is_err());
    }

    #[tokio::test]
    async fn capabilities_name_the_driver_its_extension_and_the_default_image() {
        use openshell_core::extension_protocol::{
            COMPUTE_LAUNCH_AUTHENTICATION, ExtensionFamily, gateway_metadata,
        };
        let capabilities = async |config: Config| {
            let (_dir, driver) = driver(config);
            driver
                .get_capabilities(Request::new(GetCapabilitiesRequest {
                    gateway: Some(gateway_metadata(ExtensionFamily::Compute)),
                }))
                .await
                .unwrap()
                .into_inner()
        };
        let config = example();
        let caps = capabilities(config.clone()).await;
        assert_eq!(caps.driver_name, "substrate");
        let contract = ExtensionFamily::Compute.contract_capability();
        let extension = caps.extension.unwrap();
        assert_eq!(extension.supported_capabilities, [contract.as_str()]);
        assert_eq!(
            extension.required_capabilities,
            [contract.as_str(), COMPUTE_LAUNCH_AUTHENTICATION]
        );
        assert!(caps.resource_capabilities.is_some());
        assert!(caps.resource_admission_policy.starts_with("v1:"));
        assert_eq!(Some(caps.default_image), config.images.default);

        let mut no_default = config;
        no_default.images.default = None;
        assert_eq!(capabilities(no_default).await.default_image, "");

        // A gateway that signs no launch does not get the driver.
        let mut gateway = gateway_metadata(ExtensionFamily::Compute);
        gateway
            .supported_capabilities
            .retain(|capability| capability != COMPUTE_LAUNCH_AUTHENTICATION);
        let (_dir, driver) = driver(example());
        let refused = driver
            .get_capabilities(Request::new(GetCapabilitiesRequest {
                gateway: Some(gateway),
            }))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    }
}
