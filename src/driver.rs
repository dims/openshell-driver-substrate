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
use crate::plan::{self, Launch};
use crate::substrate::ActorWriter;
use crate::tickets::Tickets;
use crate::{ateapi, lifecycle, registry, shape, watch};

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

/// How long a start waits for a worker with room. One is free again when
/// another sandbox stops or is deleted.
const START_ROOM_WAIT: Duration = Duration::from_secs(120);

/// The time between two resumes of a start that waits for room.
const ROOM_POLL: Duration = Duration::from_secs(2);

/// Driver entry point.
#[derive(Clone)]
pub struct SubstrateComputeDriver {
    config: Arc<Config>,
    /// The gateway the supervisors dial, put into every launch.
    gateway: Arc<plan::Gateway>,
    /// The driver's key. Each template names its public half and holds
    /// the keys of the agents, which are made from it.
    key: SecretKey,
    control: Arc<dyn ActorWriter>,
    /// The launch of each start under way, where the endpoint of the agents
    /// reads it.
    tickets: Arc<Tickets>,
    /// The gateway's name for each sandbox.
    registry: Arc<registry::Registry>,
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
        tickets: Arc<Tickets>,
        registry: Arc<registry::Registry>,
        notices: watch::Notices,
    ) -> Self {
        Self {
            config: Arc::new(config),
            gateway: Arc::new(gateway),
            key,
            control,
            tickets,
            registry,
            notices,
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
    /// agents of the actor get `launch` while the calls run: `ResumeActor`
    /// boots the actor and returns when each agent runs a part, or when an
    /// agent reported that a container has no child. A start with a report
    /// fails and reverts the actor, which then holds no worker. A start
    /// whose launch the agents did not take fails too. A failure carries
    /// what an agent reported. The resume waits `room` for
    /// a worker with room.
    async fn start(
        &self,
        actor: &ateapi::ObjectRef,
        read: &ateapi::Actor,
        launch: Launch,
        room: Duration,
    ) -> Result<(), Status> {
        let name = &actor.name;
        let uid = read.metadata.as_ref().map_or("", |m| m.uid.as_str());
        let start = self.tickets.put(name, uid, launch).ok_or_else(|| {
            Status::aborted(format!("another start of actor {name} is under way"))
        })?;
        self.send(actor, read, lifecycle::start(state_of(read)), room)
            .await
            .map_err(|status| match self.tickets.failed(name, uid) {
                Some(report) => Status::new(
                    status.code(),
                    format!("{}; an agent reported: {report}", status.message()),
                ),
                None => status,
            })?;
        if let Some(report) = self.tickets.failed(name, uid) {
            return Err(Status::failed_precondition(
                match self.revert(actor, uid).await {
                    Ok(()) => format!(
                        "actor {name} had no child in a container and is stopped again; an agent reported: {report}"
                    ),
                    Err(status) => format!(
                        "actor {name} runs with no child in a container; an agent reported: {report}; RevertActor failed: {}",
                        status.message()
                    ),
                },
            ));
        }
        // The resume was no boot, or the agents of the boot have the parts
        // of an earlier start.
        if !start.taken() {
            return Err(Status::unavailable(format!(
                "actor {name} runs, and its agents did not take the launch of this start"
            )));
        }
        Ok(())
    }

    /// `RevertActor` for the actor of `uid` as it is now.
    async fn revert(&self, actor: &ateapi::ObjectRef, uid: &str) -> Result<(), Status> {
        let read = self
            .control
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor.clone()),
            })
            .await?;
        if read.metadata.as_ref().is_none_or(|m| m.uid != uid) {
            return Err(Status::aborted(format!(
                "the name {} has a later actor",
                actor.name
            )));
        }
        self.send(actor, &read, &[lifecycle::Call::Revert], Duration::ZERO)
            .await
    }

    /// The calls of `lifecycle::stop`.
    ///
    /// `ABORTED` means the actor is not the one the driver read, or another
    /// operation holds it. The driver reads and decides one more time.
    async fn checkpoint(&self, actor_name: String) -> Result<(), Status> {
        let actor = ateapi::ObjectRef {
            atespace: self.config.substrate.atespace.clone(),
            name: actor_name,
        };
        match self.checkpoint_as_read(&actor).await {
            Err(status) if status.code() == tonic::Code::Aborted => {
                self.checkpoint_as_read(&actor).await
            }
            result => result,
        }
    }

    async fn checkpoint_as_read(&self, actor: &ateapi::ObjectRef) -> Result<(), Status> {
        let read = self
            .control
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor.clone()),
            })
            .await?;
        let state = state_of(&read);
        if lifecycle::stop_is_refused(state) {
            return Err(stop_refused(&actor.name, state));
        }
        self.send(actor, &read, lifecycle::stop(state), Duration::ZERO)
            .await
    }

    /// Send `calls` for the actor as `read` has it. Each call names the uid
    /// of the read, so it cannot reach a later actor of the name. A revert
    /// names the version too: RevertActor on an actor that runs again
    /// discards its state. A suspend ends with the snapshot in durable
    /// storage. A resume waits `room` for a worker with room.
    async fn send(
        &self,
        actor: &ateapi::ObjectRef,
        read: &ateapi::Actor,
        calls: &[lifecycle::Call],
        room: Duration,
    ) -> Result<(), Status> {
        let metadata = read.metadata.clone().unwrap_or_default();
        for call in calls {
            match call {
                lifecycle::Call::Resume => self.resume(actor, &metadata.uid, room).await?,
                lifecycle::Call::Suspend => {
                    self.control
                        .suspend_actor(ateapi::SuspendActorRequest {
                            actor: Some(actor.clone()),
                            options: Some(ateapi::SuspendOptions {
                                mode: ateapi::DurabilityMode::Synchronous as i32,
                                uid: metadata.uid.clone(),
                                ..Default::default()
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
        Ok(())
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
    ) -> Result<(), Status> {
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

    /// Drop the registry entries of actors that no longer exist: a delete
    /// the driver did not see through, or a cluster rebuilt under the same
    /// state directory. The number of actors dropped.
    pub async fn reap_orphans(&self) -> Result<usize, Status> {
        let live: HashSet<String> =
            watch::driver_actors(&*self.control, &self.config.substrate.atespace)
                .await?
                .into_iter()
                .filter_map(|a| a.metadata.map(|m| m.name))
                .collect();
        let orphans = self
            .registry
            .sweep(&live)
            .map_err(|e| Status::internal(format!("reaping registry entries: {e}")))?;
        Ok(orphans.len())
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
            ExtensionFamily, extension_metadata, validate_gateway_metadata,
        };
        let extension = Some(extension_metadata(
            ExtensionFamily::Compute,
            "openshell-driver-substrate",
            env!("CARGO_PKG_VERSION"),
            // No suspend-resume: the gateway's resume starts a new
            // generation, which restarts the workload as a start does.
            [],
        ));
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
        let actor = self
            .control
            .get_actor(ateapi::GetActorRequest {
                actor: Some(ateapi::ObjectRef {
                    atespace: self.config.substrate.atespace.clone(),
                    name: actor_name.clone(),
                }),
            })
            .await
            .map_err(|status| {
                if status.code() == tonic::Code::NotFound {
                    Status::not_found(format!("sandbox {actor_name} not found"))
                } else {
                    status
                }
            })?;

        Ok(Response::new(GetSandboxResponse {
            sandbox: Some(actor_to_driver_sandbox(
                &actor,
                &self.registry.names(),
                &self.tickets,
            )),
        }))
    }

    async fn list_sandboxes(
        &self,
        _request: Request<ListSandboxesRequest>,
    ) -> Result<Response<ListSandboxesResponse>, Status> {
        let actors = watch::driver_actors(&*self.control, &self.config.substrate.atespace).await?;
        let names = self.registry.names();
        let sandboxes = actors
            .iter()
            .map(|a| actor_to_driver_sandbox(a, &names, &self.tickets))
            .collect();
        Ok(Response::new(ListSandboxesResponse { sandboxes }))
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
        match control
            .create_actor(ateapi::CreateActorRequest {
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
            })
            .await
        {
            Ok(()) => {}
            // A retried create finds its actor already there, and starting it
            // is still the right next step.
            Err(status) if status.code() == tonic::Code::AlreadyExists => {}
            Err(status) => return Err(status),
        }
        // One read gives the template and the uid, so the resume is guarded
        // to the actor whose template was checked. An actor of another
        // template is somebody else's.
        let actor = control
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor_ref.clone()),
            })
            .await?;
        let existing = actor
            .actor_template
            .as_ref()
            .map(|t| t.name.clone())
            .unwrap_or_default();
        if existing != template_name {
            return Err(Status::already_exists(format!(
                "actor {actor_name} exists with template {existing}, not {template_name}"
            )));
        }
        // Before the first resume: the egress caches a missing policy.
        let of_sandbox = sandbox.spec.as_ref().and_then(|s| s.policy.as_ref());
        let (rules, skipped) = shape::egress_rules(&self.config, of_sandbox);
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
        if !skipped.is_empty() {
            let message = format!(
                "the egress policy of the actor has no rule for: {}",
                skipped.join(", ")
            );
            tracing::warn!(actor = actor_name, "{message}");
            self.notices
                .event(&actor_name, "Warning", "EgressSkipped", message);
        }
        let launch = self.plan(&actor, &sandbox, &launch_authentication)?;
        // The gateway deletes a sandbox whose create failed, and a client
        // reads Substrate's text: no wait for room.
        self.start(&actor_ref, &actor, launch, Duration::ZERO)
            .await?;

        Ok(Response::new(CreateSandboxResponse::default()))
    }

    async fn start_sandbox(
        &self,
        request: Request<StartSandboxRequest>,
    ) -> Result<Response<StartSandboxResponse>, Status> {
        let req = request.into_inner();
        let actor_name = require_actor_name(&req.sandbox_id, &req.name)?;
        // A start brings the credentials of a new generation, and the agents
        // of the actor get them at its boot. Without the spec there is no
        // launch to plan.
        let sandbox = req.sandbox.as_ref().ok_or_else(|| {
            Status::failed_precondition("the gateway sent no sandbox with the start")
        })?;
        require_launch_authentication(&req.launch_authentication)?;
        let actor_ref = ateapi::ObjectRef {
            atespace: self.config.substrate.atespace.clone(),
            name: actor_name.clone(),
        };
        let read = self
            .control
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor_ref.clone()),
            })
            .await?;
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
        self.start(&actor_ref, &read, launch, START_ROOM_WAIT)
            .await?;
        Ok(Response::new(StartSandboxResponse::default()))
    }

    async fn stop_sandbox(
        &self,
        request: Request<StopSandboxRequest>,
    ) -> Result<Response<StopSandboxResponse>, Status> {
        let req = request.into_inner();
        let actor_name = require_actor_name(&req.sandbox_id, &req.name)?;
        self.checkpoint(actor_name).await?;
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
        // Before the delete, so the poll that finds the actor gone already
        // knows the sandbox.
        self.notices.deleting(&actor_name);
        // Substrate deletes a running or a suspended actor alike. The
        // template stays: other actors may share it.
        let result = self
            .control
            .delete_actor(ateapi::DeleteActorRequest {
                actor: Some(ateapi::ObjectRef {
                    atespace: self.config.substrate.atespace.clone(),
                    name: actor_name.clone(),
                }),
                options: None,
            })
            .await;
        let deleted = match result {
            Ok(()) => true,
            Err(status) if status.code() == tonic::Code::NotFound => false,
            Err(other) => return Err(other),
        };
        self.tickets.forget(&actor_name);
        self.registry
            .remove(&actor_name)
            .map_err(|e| registry_error(&actor_name, &e))?;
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
            self.tickets.clone(),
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

    /// A driver on an empty state directory and a fake Substrate; the
    /// directory lives as long as it.
    fn driver(config: Config) -> (tempfile::TempDir, SubstrateComputeDriver) {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry::Registry::open(dir.path().join("sandboxes")).unwrap();
        let control = Arc::new(fake::FakeControl::default());
        (
            dir,
            SubstrateComputeDriver::new(
                config,
                plan::Gateway::default(),
                shape::tests::key(),
                control,
                Arc::default(),
                Arc::new(registry),
                watch::Notices::default(),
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

    #[tokio::test]
    async fn capabilities_name_the_driver_its_extension_and_the_default_image() {
        use openshell_core::extension_protocol::{ExtensionFamily, gateway_metadata};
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
        assert_eq!(
            caps.extension.unwrap().supported_capabilities,
            [ExtensionFamily::Compute.contract_capability()]
        );
        assert!(caps.resource_capabilities.is_some());
        assert!(caps.resource_admission_policy.starts_with("v1:"));
        assert_eq!(Some(caps.default_image), config.images.default);

        let mut no_default = config;
        no_default.images.default = None;
        assert_eq!(capabilities(no_default).await.default_image, "");
    }
}
