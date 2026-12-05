// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The `ComputeDriver` service: each call of the gateway as `ateapi.Control`
//! calls. Which calls a start, a stop and a hold send is in `lifecycle`.

use std::collections::{HashMap, HashSet};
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
use tokio::sync::{Mutex, broadcast};
use tonic::{Request, Response, Status};

use crate::conditions::actor_to_driver_sandbox;
use crate::config::Config;
use crate::substrate::ActorWriter;
use crate::{ateapi, bundle, launch, lifecycle, registry, shape, watch};

/// How many deletes a watch loop can fall behind between two polls.
const DELETING_CHANNEL_BUFFER: usize = 1024;

const DRIVER_NAME: &str = "substrate";

/// The time between two reads of a template whose golden snapshot is not
/// there yet.
const TEMPLATE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Driver entry point.
#[derive(Clone)]
pub struct SubstrateComputeDriver {
    config: Arc<Config>,
    /// The gateway the supervisors dial, put into every bundle.
    gateway: Arc<bundle::Gateway>,
    control: Arc<dyn ActorWriter>,
    /// Where the launch endpoint reads from.
    bundles: Arc<launch::BundleStore>,
    /// The gateway's name for each sandbox and its stop mark. The mark goes
    /// on before the checkpoint and off before the next resume.
    registry: Arc<registry::Registry>,
    /// One lock per actor around a stop, a start and the suspend of an actor
    /// resumed behind the gateway's stop, so they do not interleave.
    locks: Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// The sandboxes `delete_sandbox` was asked to delete, for the watch
    /// loops: one created and deleted between two polls is in no snapshot,
    /// and the gateway waits for its deleted event.
    deleting: broadcast::Sender<String>,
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
        gateway: bundle::Gateway,
        control: Arc<dyn ActorWriter>,
        bundles: Arc<launch::BundleStore>,
        registry: Arc<registry::Registry>,
    ) -> Self {
        Self {
            config: Arc::new(config),
            gateway: Arc::new(gateway),
            control,
            bundles,
            registry,
            locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            deleting: broadcast::channel(DELETING_CHANNEL_BUFFER).0,
            closing: tokio::sync::watch::channel(false).0,
        }
    }

    /// Ends every watch stream, for a server that drains its calls: a watch
    /// stream ends only with its client, and the drain waits for it.
    pub fn close_watches(&self) {
        self.closing.send_replace(true);
    }

    fn actor_lock(&self, name: &str) -> Arc<Mutex<()>> {
        self.locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(name.to_string())
            .or_default()
            .clone()
    }

    fn mark_stopped(&self, name: &str, stopped: bool) -> Result<(), Status> {
        self.registry
            .set_stopped(name, stopped)
            .map_err(|e| registry_error(name, &e))
    }

    /// Store the bundle the launcher inside the actor fetches.
    async fn store_bundle(
        &self,
        name: &str,
        sandbox: &DriverSandbox,
        launch_authentication: &[u8],
        actor_uid: &str,
    ) -> Result<(), Status> {
        let bundle = bundle::build(sandbox, launch_authentication, &self.gateway, actor_uid)
            .map_err(Status::failed_precondition)?;
        self.bundles
            .put(name, bundle)
            .await
            .map_err(|e| Status::internal(format!("storing the bundle of {name}: {e}")))
    }

    /// The calls of `lifecycle::stop`. The mark goes on before the first of
    /// them, so a stop cut in flight reads as Stopped.
    ///
    /// `ABORTED` means the actor is not the one the driver read, or another
    /// operation holds it. The driver reads and decides one more time.
    async fn checkpoint(&self, actor_name: String) -> Result<(), Status> {
        let lock = self.actor_lock(&actor_name);
        let _held = lock.lock().await;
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
        self.mark_stopped(&actor.name, true)?;
        self.send(actor, &read, lifecycle::stop(state_of(&read)))
            .await
    }

    /// Send `calls` for the actor as `read` has it. Each call names the uid
    /// of the read, so it cannot reach a later actor of the name. A revert
    /// names the version too: RevertActor on an actor that runs again
    /// discards its state. A suspend ends with the snapshot in durable
    /// storage.
    async fn send(
        &self,
        actor: &ateapi::ObjectRef,
        read: &ateapi::Actor,
        calls: &[lifecycle::Call],
    ) -> Result<(), Status> {
        let metadata = read.metadata.clone().unwrap_or_default();
        for call in calls {
            match call {
                lifecycle::Call::Resume => {
                    self.control
                        .resume_actor(ateapi::ResumeActorRequest {
                            actor: Some(actor.clone()),
                            options: Some(ateapi::resume_actor_request::Options {
                                uid: metadata.uid.clone(),
                                ..Default::default()
                            }),
                        })
                        .await?;
                }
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

    /// The calls of `lifecycle::hold`, for an actor that the watch loop saw
    /// run behind the gateway's stop. Runs off the watch loop.
    async fn suspend_again(self, name: String) {
        let lock = self.actor_lock(&name);
        let _held = lock.lock().await;
        if !self.registry.stopped().contains(&name) {
            return;
        }
        let actor = ateapi::ObjectRef {
            atespace: self.config.substrate.atespace.clone(),
            name: name.clone(),
        };
        let Ok(read) = self
            .control
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor.clone()),
            })
            .await
        else {
            return;
        };
        let calls = lifecycle::hold(state_of(&read), true);
        if calls.is_empty() {
            return;
        }
        tracing::info!(%name, "actor resumed behind the gateway's stop; suspending it again");
        if let Err(status) = self.send(&actor, &read, calls).await {
            tracing::warn!(%name, %status, "suspending the actor again failed");
        }
    }

    /// Create `template` under `name` when it is not there, then wait for its
    /// golden snapshot. With the same name and a healthy template, the calls
    /// are `CreateActorTemplate` (`AlreadyExists`) and one `GetActorTemplate`.
    async fn ensure_template(
        &self,
        name: &str,
        mut template: ateapi::ActorTemplate,
    ) -> Result<(), Status> {
        let atespace = &self.config.substrate.atespace;
        let template_ref = ateapi::ObjectRef {
            atespace: atespace.clone(),
            name: name.to_string(),
        };
        // The server's code stands: InvalidArgument and PermissionDenied are
        // not transient.
        let rpc_failed = |source: Status| {
            Status::new(
                source.code(),
                format!(
                    "Substrate RPC failed while managing ActorTemplate {atespace}/{name}: {source}"
                ),
            )
        };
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
            Ok(()) => {}
            // Same name means the same inputs, so the existing golden
            // snapshot is valid for this sandbox too.
            Err(status) if status.code() == tonic::Code::AlreadyExists => {}
            Err(status) => return Err(rpc_failed(status)),
        }

        let timeout = Duration::from_secs(self.config.substrate.template_ready_timeout_secs);
        let started = tokio::time::Instant::now();
        loop {
            let read = self
                .control
                .get_actor_template(ateapi::GetActorTemplateRequest {
                    actor_template: Some(template_ref.clone()),
                })
                .await
                .map_err(rpc_failed)?;
            if let Some(golden) = read
                .status
                .as_ref()
                .and_then(|s| s.golden_snapshot_status.as_ref())
            {
                if !golden.error_message.is_empty() {
                    // Terminal. Delete the template so the next create
                    // rebuilds the golden snapshot instead of finding this
                    // failure again.
                    if let Err(status) = self
                        .control
                        .delete_actor_template(ateapi::DeleteActorTemplateRequest {
                            actor_template: Some(template_ref),
                            options: None,
                        })
                        .await
                    {
                        tracing::warn!(%atespace, %name, %status, "failed template not deleted");
                    }
                    return Err(Status::failed_precondition(format!(
                        "ActorTemplate {atespace}/{name} failed during golden-snapshot creation: {}",
                        golden.error_message
                    )));
                }
                if golden.golden_tag.is_some() {
                    return Ok(());
                }
            }
            if started.elapsed() > timeout {
                return Err(Status::deadline_exceeded(format!(
                    "timed out waiting for ActorTemplate {atespace}/{name} to reach Ready"
                )));
            }
            tokio::time::sleep(TEMPLATE_POLL_INTERVAL).await;
        }
    }

    /// Drop the bundles and the registry entries of actors that no longer
    /// exist: a delete the driver did not see through, or a cluster rebuilt
    /// under the same state directory. The number of actors dropped.
    pub async fn reap_orphans(&self) -> Result<usize, Status> {
        let live: HashSet<String> =
            watch::driver_actors(&*self.control, &self.config.substrate.atespace)
                .await?
                .into_iter()
                .filter_map(|a| a.metadata.map(|m| m.name))
                .collect();
        let mut orphans: HashSet<String> = self
            .bundles
            .sweep(&live)
            .await
            .map_err(|e| Status::internal(format!("reaping bundles: {e}")))?
            .into_iter()
            .collect();
        orphans.extend(
            self.registry
                .sweep(&live)
                .map_err(|e| Status::internal(format!("reaping registry entries: {e}")))?,
        );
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

/// A sandbox runs only on the bundle its gateway signs, so a create or start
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
        shape::request(&sandbox, &self.config.size)?;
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
                &self.registry.stopped(),
            )),
        }))
    }

    async fn list_sandboxes(
        &self,
        _request: Request<ListSandboxesRequest>,
    ) -> Result<Response<ListSandboxesResponse>, Status> {
        let actors = watch::driver_actors(&*self.control, &self.config.substrate.atespace).await?;
        let names = self.registry.names();
        let stopped = self.registry.stopped();
        let sandboxes = actors
            .iter()
            .map(|a| actor_to_driver_sandbox(a, &names, &stopped))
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
        let request = shape::request(&sandbox, &self.config.size)?;
        let actor_name = require_actor_name(&sandbox.id, &sandbox.name)?;
        let launch_authentication = sandbox
            .spec
            .as_ref()
            .map(|s| s.launch_authentication.clone())
            .unwrap_or_default();
        require_launch_authentication(&launch_authentication)?;
        let atespace = self.config.substrate.atespace.clone();

        let template = shape::template(&self.config, &request.image, request.size);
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
            // A retried create finds its actor already there, and resuming it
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
        let actor_uid = actor
            .metadata
            .as_ref()
            .map(|m| m.uid.clone())
            .unwrap_or_default();
        // Before the first resume: the egress caches a missing policy.
        let policy = |metadata| ateapi::EgressPolicy {
            metadata: Some(metadata),
            rules: shape::egress_rules(&self.config),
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
        self.store_bundle(&actor_name, &sandbox, &launch_authentication, &actor_uid)
            .await?;
        self.mark_stopped(&actor_name, false)?;
        self.send(&actor_ref, &actor, lifecycle::start(state_of(&actor)))
            .await?;

        Ok(Response::new(CreateSandboxResponse::default()))
    }

    async fn start_sandbox(
        &self,
        request: Request<StartSandboxRequest>,
    ) -> Result<Response<StartSandboxResponse>, Status> {
        let req = request.into_inner();
        let actor_name = require_actor_name(&req.sandbox_id, &req.name)?;
        // A start brings a new generation's credentials; the launcher inside
        // the actor picks them up after the restore. Without the spec there
        // is no bundle to build.
        let launch_authentication: &[u8] = match &req.sandbox {
            Some(_) => &req.launch_authentication,
            None => &[],
        };
        require_launch_authentication(launch_authentication)?;
        let lock = self.actor_lock(&actor_name);
        let _held = lock.lock().await;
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
        if let Some(sandbox) = &req.sandbox {
            let uid = read.metadata.as_ref().map_or("", |m| m.uid.as_str());
            self.registry
                .put(&actor_name, &sandbox.name)
                .map_err(|e| registry_error(&actor_name, &e))?;
            self.store_bundle(&actor_name, sandbox, launch_authentication, uid)
                .await?;
        }
        self.mark_stopped(&actor_name, false)?;
        let started = self
            .send(&actor_ref, &read, lifecycle::start(state_of(&read)))
            .await;
        if let Err(status) = started {
            self.mark_stopped(&actor_name, true)?;
            return Err(status);
        }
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
        // knows the sandbox. No watch loop is an error to ignore.
        let _ = self.deleting.send(actor_name.clone());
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
        self.bundles
            .remove(&actor_name)
            .await
            .map_err(|e| Status::internal(format!("bundle of {actor_name}: {e}")))?;
        self.registry
            .remove(&actor_name)
            .map_err(|e| registry_error(&actor_name, &e))?;
        Ok(Response::new(DeleteSandboxResponse { deleted }))
    }

    async fn watch_sandboxes(
        &self,
        _request: Request<WatchSandboxesRequest>,
    ) -> Result<Response<Self::WatchSandboxesStream>, Status> {
        let driver = self.clone();
        Ok(Response::new(watch::stream(
            self.control.clone(),
            self.config.substrate.atespace.clone(),
            self.registry.clone(),
            // Here and not in the watch's task: a delete can end before the
            // task runs.
            self.deleting.subscribe(),
            self.closing.subscribe(),
            move |name| {
                tokio::spawn(driver.clone().suspend_again(name));
            },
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
        let store = launch::BundleStore::open(dir.path().join("bundles")).unwrap();
        let registry = registry::Registry::open(dir.path().join("sandboxes")).unwrap();
        let control = Arc::new(fake::FakeControl::default());
        (
            dir,
            SubstrateComputeDriver::new(
                config,
                bundle::Gateway::default(),
                control,
                Arc::new(store),
                Arc::new(registry),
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
