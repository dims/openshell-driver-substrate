// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Agent Substrate compute driver for OpenShell.
//!
//! Maps OpenShell's `ComputeDriver` gRPC contract onto Substrate's
//! `ateapi.Control`: an OpenShell sandbox is a Substrate `Actor`, created
//! against a content-addressed, auto-synthesized `ActorTemplate` (see
//! `template.rs`). `create`/`start` -> `CreateActor`+`ResumeActor`, `stop` ->
//! `SuspendActor`, `delete` -> `DeleteActor`. The driver runs as its own
//! out-of-process binary (`main.rs`) speaking the same `ComputeDriverServer`
//! protocol as OpenShell's in-tree Docker/Podman/Kubernetes drivers, so
//! wiring it in is gateway configuration, not a source change.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use openshell_core::proto::compute::v1::{
    AuthenticateSandboxRequest, AuthenticateSandboxResponse, CpuResourceCapabilities,
    CreateSandboxRequest, CreateSandboxResponse, DeleteSandboxRequest, DeleteSandboxResponse,
    DeleteWorkspaceRequest, DeleteWorkspaceResponse, DriverCondition, DriverSandbox,
    DriverSandboxStatus, EnsureWorkspaceRequest, EnsureWorkspaceResponse, GetCapabilitiesRequest,
    GetCapabilitiesResponse, GetSandboxRequest, GetSandboxResponse, ListSandboxesRequest,
    ListSandboxesResponse, MemoryResourceCapabilities, ResourceCapabilities, StartSandboxRequest,
    StartSandboxResponse, StopSandboxRequest, StopSandboxResponse, SuspendSandboxRequest,
    SuspendSandboxResponse, ValidateSandboxCreateRequest, ValidateSandboxCreateResponse,
    WatchSandboxesDeletedEvent, WatchSandboxesEvent, WatchSandboxesRequest,
    WatchSandboxesSandboxEvent, compute_driver_server::ComputeDriver, watch_sandboxes_event,
};
use tokio::sync::{Mutex, broadcast, mpsc, watch};
use tokio_stream::{Stream, wrappers::ReceiverStream};
use tonic::{Request, Response, Status};

pub use control::{ApiConfig, ApiControl, Control};

/// Poll interval for the synthetic `watch_sandboxes` stream. `ateapi.Control`
/// has no streaming watch RPC, so the driver materialises one by diffing
/// successive `ListActors` calls.
const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Bounded channel capacity for the watch stream.
const WATCH_CHANNEL_BUFFER: usize = 64;

/// How many deletes a watch loop can fall behind between two polls.
const DELETING_CHANNEL_BUFFER: usize = 1024;

/// `ListActors` page size. ate-api-server caps a page at 1000 and treats 0
/// as that cap, so this is the largest page it serves.
const LIST_PAGE_SIZE: i32 = 1000;

/// `Ready` reasons the gateway treats as transient. Any reason not on its
/// allowlist (`is_terminal_failure_reason` in openshell-server) turns a
/// `Ready=False` condition into a sticky `Error`.
const REASON_RUNNING: &str = "ContainerRunning";
const REASON_STARTING: &str = "ContainerStarting";

/// Generated tonic client for Substrate's `ateapi.Control` service.
/// `build.rs` compiles it from the proto at the commit in `substrate.rev`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    unused_qualifications,
    missing_docs
)]
pub mod ateapi {
    tonic::include_proto!("substrate.ateapi.v1");
}

pub mod bundle;
pub mod configfile;
pub mod control;
#[cfg(test)]
mod fake;
pub mod fragment;
pub mod launch;
pub mod limits;
#[cfg(test)]
mod sequences;
pub mod template;

const DRIVER_NAME: &str = "substrate";

/// Static configuration for the Substrate driver, populated from CLI
/// flags / env vars in `main.rs`.
#[derive(Debug, Clone)]
pub struct SubstrateComputeConfig {
    /// Substrate atespace every Actor and ActorTemplate is created in.
    /// A single shared atespace is enough for a first-class driver: the
    /// `ComputeDriver` trait only carries workspace identity on
    /// `create_sandbox`, not on get/stop/start/delete, so a per-workspace
    /// atespace can't be resolved for those calls anyway.
    pub atespace: String,
    /// Labels every synthesized `ActorTemplate` selects its workers by. The
    /// pool they pick decides the sandbox class; the harness pool carries
    /// `workload=openshell-microvm`.
    pub worker_selector: BTreeMap<String, String>,
    /// Resource limits for a template whose sandbox spec names none.
    pub default_cpu_millicores: i64,
    pub default_memory_bytes: i64,
    /// How long to wait for a synthesized `ActorTemplate` to reach a
    /// golden snapshot before giving up.
    pub template_ready_timeout_secs: u64,
    /// The ActorTemplate fragment from the configuration file: the
    /// containers, volumes, resources and snapshot config every sandbox
    /// gets.
    pub template_fragment: template::Fragment,
    /// Egress rules every sandbox's actor gets before its first resume.
    pub egress_rules: Vec<ateapi::EgressRule>,
    /// The gateway the supervisors dial, put into every bundle.
    pub gateway: launch::Gateway,
    /// The image of a sandbox whose spec names none, pinned by digest. Empty
    /// means there is no default and such a create is rejected.
    pub default_image: String,
}

impl Default for SubstrateComputeConfig {
    fn default() -> Self {
        Self {
            atespace: String::from("default"),
            worker_selector: BTreeMap::from([(
                String::from("workload"),
                String::from("openshell-microvm"),
            )]),
            default_cpu_millicores: 1000,
            default_memory_bytes: 1 << 30,
            template_ready_timeout_secs: 180,
            template_fragment: template::Fragment::default(),
            egress_rules: Vec::new(),
            gateway: launch::Gateway::default(),
            default_image: String::new(),
        }
    }
}

/// Errors specific to the Substrate driver. Sits above `tonic::Status` so
/// the gRPC layer can map structured failures to the right `Code::*`.
#[derive(Debug, thiserror::Error)]
pub enum SubstrateDriverError {
    #[error("invalid Substrate api_endpoint {endpoint:?}: {source}")]
    InvalidEndpoint {
        endpoint: String,
        #[source]
        source: tonic::transport::Error,
    },
    #[error(transparent)]
    Template(#[from] template::TemplateError),
    #[error("failed to read credential file {path}: {source}")]
    CredentialFile {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

impl From<SubstrateDriverError> for Status {
    fn from(err: SubstrateDriverError) -> Self {
        match &err {
            // Driver configuration faults, not caller faults.
            SubstrateDriverError::InvalidEndpoint { .. }
            | SubstrateDriverError::CredentialFile { .. } => {
                Status::failed_precondition(err.to_string())
            }
            SubstrateDriverError::Template(template::TemplateError::InvalidSpec(_)) => {
                Status::invalid_argument(err.to_string())
            }
            SubstrateDriverError::Template(template::TemplateError::PhaseFailed { .. }) => {
                Status::failed_precondition(err.to_string())
            }
            SubstrateDriverError::Template(template::TemplateError::Timeout { .. }) => {
                Status::deadline_exceeded(err.to_string())
            }
            // The server's code stands: InvalidArgument and PermissionDenied
            // are not transient.
            SubstrateDriverError::Template(template::TemplateError::Rpc { source, .. }) => {
                Status::new(source.code(), err.to_string())
            }
        }
    }
}

/// Driver entry point.
#[derive(Clone)]
pub struct SubstrateComputeDriver {
    config: Arc<SubstrateComputeConfig>,
    control: Arc<dyn Control>,
    /// Where the launch endpoint reads from.
    bundles: Arc<launch::BundleStore>,
    /// The actors the gateway stopped, marked before the
    /// checkpoint, cleared before the next resume and by the delete. Any other
    /// suspension is Substrate's own and is reported as a wait, so the
    /// gateway keeps the sandbox's credentials for the supervisor's return.
    /// A cache of the store's `.stopped` markers, so a restart keeps the set.
    stopped: Arc<std::sync::Mutex<HashSet<String>>>,
    /// One lock per actor around a stop, a start and the suspend of an actor
    /// resumed behind the gateway's stop, so they do not interleave.
    locks: Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// The sandboxes `delete_sandbox` was asked to delete, for the watch
    /// loops: one created and deleted between two polls is in no snapshot,
    /// and the gateway waits for its deleted event.
    deleting: broadcast::Sender<String>,
    /// True from `close_watches` on.
    closing: watch::Sender<bool>,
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
        config: SubstrateComputeConfig,
        control: Arc<dyn Control>,
        bundles: Arc<launch::BundleStore>,
    ) -> Self {
        Self {
            config: Arc::new(config),
            control,
            stopped: Arc::new(std::sync::Mutex::new(bundles.stopped().clone())),
            bundles,
            locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            deleting: broadcast::channel(DELETING_CHANNEL_BUFFER).0,
            closing: watch::channel(false).0,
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
        self.bundles
            .set_stopped(name, stopped)
            .map_err(|e| Status::internal(format!("stopped marker of {name}: {e}")))?;
        let mut set = self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stopped {
            set.insert(name.to_string());
        } else {
            set.remove(name);
        }
        Ok(())
    }

    fn stopped_set(&self) -> HashSet<String> {
        self.stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn names(&self) -> HashMap<String, String> {
        self.bundles.names().await
    }

    /// Store the bundle the launcher inside the actor fetches.
    async fn store_bundle(
        &self,
        name: &str,
        sandbox: &DriverSandbox,
        launch_authentication: &[u8],
        actor_uid: &str,
    ) -> Result<(), Status> {
        let bundle = bundle::build(
            sandbox,
            launch_authentication,
            &self.config.gateway,
            actor_uid,
        )
        .map_err(Status::failed_precondition)?;
        self.bundles
            .put(name, bundle)
            .await
            .map_err(|e| Status::internal(format!("storing the bundle of {name}: {e}")))
    }

    /// A stop ends with the actor SUSPENDED and its snapshot in durable
    /// storage. A CRASHED actor cannot be checkpointed; RevertActor
    /// puts it back at its last snapshot instead, which is the gateway's
    /// Error, Stop, Start recovery. A REVERTING actor is one whose revert an
    /// earlier call left under way, and only RevertActor finishes it. The
    /// mark goes on before the RPC, so a stop cut in flight reads as Stopped.
    ///
    /// `ABORTED` means the actor is not the one the driver read, or another
    /// operation holds it. The driver reads and decides one more time.
    async fn checkpoint(&self, actor_name: String) -> Result<(), Status> {
        let lock = self.actor_lock(&actor_name);
        let _held = lock.lock().await;
        let actor = ateapi::ObjectRef {
            atespace: self.config.atespace.clone(),
            name: actor_name,
        };
        match self.checkpoint_as_read(&actor).await {
            Err(status) if status.code() == tonic::Code::Aborted => {
                self.checkpoint_as_read(&actor).await
            }
            result => result,
        }
    }

    /// One read and one write. The write names the uid the read saw. A
    /// revert names the version too: RevertActor on an actor that runs again
    /// discards its state.
    async fn checkpoint_as_read(&self, actor: &ateapi::ObjectRef) -> Result<(), Status> {
        let read = self
            .control
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor.clone()),
            })
            .await?;
        let metadata = read.metadata.unwrap_or_default();
        self.mark_stopped(&actor.name, true)?;
        if matches!(
            read.status.unwrap_or_default().state(),
            ateapi::ActorState::Crashed | ateapi::ActorState::Reverting
        ) {
            self.control
                .revert_actor(ateapi::RevertActorRequest {
                    actor: Some(actor.clone()),
                    options: Some(ateapi::revert_actor_request::Options {
                        version: metadata.version,
                        uid: metadata.uid,
                    }),
                })
                .await
        } else {
            self.control
                .suspend_actor(ateapi::SuspendActorRequest {
                    actor: Some(actor.clone()),
                    options: Some(ateapi::SuspendOptions {
                        mode: ateapi::DurabilityMode::Synchronous as i32,
                        uid: metadata.uid,
                        ..Default::default()
                    }),
                })
                .await
        }
    }

    /// Substrate resumed an actor the gateway had stopped: an operator, or a
    /// request through the router. The gateway's stop stands, so the actor
    /// is suspended again. Runs off the watch loop.
    async fn suspend_again(self, name: String) {
        let lock = self.actor_lock(&name);
        let _held = lock.lock().await;
        if !self.stopped_set().contains(&name) {
            return;
        }
        let actor = ateapi::ObjectRef {
            atespace: self.config.atespace.clone(),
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
        if read.status.unwrap_or_default().state() != ateapi::ActorState::Running {
            return;
        }
        tracing::info!(%name, "actor resumed behind the gateway's stop; suspending it again");
        if let Err(status) = self
            .control
            .suspend_actor(ateapi::SuspendActorRequest {
                actor: Some(actor),
                options: Some(ateapi::SuspendOptions {
                    mode: ateapi::DurabilityMode::Synchronous as i32,
                    uid: read.metadata.unwrap_or_default().uid,
                    ..Default::default()
                }),
            })
            .await
        {
            tracing::warn!(%name, %status, "suspending the actor again failed");
        }
    }

    /// Drop the bundles and marks of actors that no longer exist: a delete the
    /// driver did not see through, or a cluster rebuilt under the same store.
    pub async fn reap_orphan_bundles(&self) -> Result<usize, Status> {
        let live: HashSet<String> = list_driver_actors(&*self.control, &self.config.atespace)
            .await?
            .into_iter()
            .filter_map(|a| a.metadata.map(|m| m.name))
            .collect();
        let orphans = reap_orphans(&self.bundles, &live)
            .await
            .map_err(|e| Status::internal(format!("reaping bundles: {e}")))?;
        for name in &orphans {
            self.mark_stopped(name, false)?;
        }
        Ok(orphans.len())
    }
}

/// Remove every bundle whose actor is not in `live`; the names removed.
async fn reap_orphans(
    store: &launch::BundleStore,
    live: &HashSet<String>,
) -> std::io::Result<Vec<String>> {
    let mut removed = Vec::new();
    for name in store.names().await.into_keys() {
        if !live.contains(&name) {
            store.remove(&name).await?;
            store.set_stopped(&name, false)?;
            removed.push(name);
        }
    }
    Ok(removed)
}

type WatchStream = Pin<Box<dyn Stream<Item = Result<WatchSandboxesEvent, Status>> + Send>>;

/// Project a Substrate `Actor` into the gateway-facing `DriverSandbox`
/// shape. The actor is named by the sandbox id; the gateway's own name for
/// it comes from the bundle when there is one, and the gateway takes the
/// name from every snapshot, so an actor without a bundle shows under its
/// id. `spec` is `None`: the gateway already has the spec it gave us at
/// create time.
fn actor_to_driver_sandbox(
    actor: &ateapi::Actor,
    names: &HashMap<String, String>,
    stopped: &HashSet<String>,
) -> DriverSandbox {
    let meta = actor.metadata.clone().unwrap_or_default();
    DriverSandbox {
        id: meta.name.clone(),
        name: names
            .get(&meta.name)
            .cloned()
            .unwrap_or_else(|| meta.name.clone()),
        namespace: meta.atespace.clone(),
        spec: None,
        status: Some(actor_to_driver_status(actor, stopped.contains(&meta.name))),
        workspace: meta.atespace,
    }
}

fn actor_to_driver_status(actor: &ateapi::Actor, gateway_stopped: bool) -> DriverSandboxStatus {
    let name = actor
        .metadata
        .as_ref()
        .map(|m| m.name.clone())
        .unwrap_or_default();
    let status = actor.status.clone().unwrap_or_default();
    let state = status.state();
    let instance_id = status
        .worker_assignment
        .as_ref()
        .map(|w| w.worker_pod.clone())
        .unwrap_or_default();
    DriverSandboxStatus {
        name,
        instance_id,
        agent_fd: String::new(),
        sandbox_fd: String::new(),
        conditions: actor_state_conditions(
            state,
            gateway_stopped,
            status.crash.as_ref().map_or("", |c| c.message.as_str()),
        ),
        deleting: state == ateapi::ActorState::Deleting,
        resolved_identity: None,
        fence_evidence: None,
    }
}

fn condition(r#type: &str, status: &str, reason: &str, message: &str) -> DriverCondition {
    DriverCondition {
        r#type: r#type.to_string(),
        status: status.to_string(),
        reason: reason.to_string(),
        message: message.to_string(),
        transition_time: None,
    }
}

/// Conditions the gateway derives `SandboxPhase` from. `Ready=True` is
/// Ready. `Suspended=True` without `Ready=True` is Stopped. `Ready=False`
/// is a sticky Error unless its reason is on the gateway's transient
/// allowlist, so in-flight states carry a transient reason or no `Ready`
/// condition at all. A crashed actor is a deliberate Error: it needs
/// `RevertActor`.
/// Its message carries `crash`, Substrate's reason, when there is one.
///
/// A stop retires the sandbox's credentials on the gateway. While
/// `gateway_stopped` holds, from the stop to the next start, a running,
/// resuming, reverting or suspended actor is therefore Stopped whatever
/// Substrate did with it, and a suspending one shows the `PodTerminating`
/// row the gateway's recovery reads as a stop in flight. A suspension the
/// gateway did not ask for (`gateway_stopped` false: an operator or a policy
/// on the Substrate side) is reported as Provisioning instead: the
/// supervisor inside the snapshot still holds valid credentials, and the
/// gateway is Ready again when Substrate resumes the actor and the
/// supervisor reconnects.
fn actor_state_conditions(
    state: ateapi::ActorState,
    gateway_stopped: bool,
    crash: &str,
) -> Vec<DriverCondition> {
    use ateapi::ActorState::{
        Crashed, Deleting, Resuming, Reverting, Running, Suspended, Suspending, Unspecified,
    };
    use openshell_core::driver_utils::{CONDITION_EXITED, CONDITION_STOPPED};
    match state {
        // A gateway stop holds whatever Substrate does with the actor.
        Running | Resuming | Reverting | Suspended if gateway_stopped => vec![
            condition(
                "Suspended",
                "True",
                "Suspended",
                "actor is stopped by the gateway; start it to resume",
            ),
            condition(
                "Ready",
                "False",
                CONDITION_STOPPED,
                "actor is stopped by the gateway",
            ),
        ],
        Running => vec![condition(
            "Ready",
            "True",
            REASON_RUNNING,
            "actor is running",
        )],
        // The reason the gateway's lifecycle recovery reads as a stop in flight.
        Suspending if gateway_stopped => vec![condition(
            "Suspended",
            "False",
            "PodTerminating",
            "actor is being checkpointed",
        )],
        Suspending | Suspended => vec![condition(
            "Ready",
            "False",
            "DependenciesNotReady",
            "actor is checkpointed by Substrate; it is back when Substrate resumes it",
        )],
        Resuming => vec![condition(
            "Ready",
            "False",
            REASON_STARTING,
            "actor is being restored",
        )],
        Reverting => vec![condition(
            "Ready",
            "False",
            REASON_STARTING,
            "actor is reverting to its snapshot",
        )],
        Crashed => vec![condition(
            "Ready",
            "False",
            CONDITION_EXITED,
            &format!(
                "actor crashed{}{crash}; it needs RevertActor before it can start",
                if crash.is_empty() { "" } else { ": " }
            ),
        )],
        Deleting => vec![condition(
            "Ready",
            "False",
            CONDITION_STOPPED,
            "actor is being deleted",
        )],
        Unspecified => vec![condition(
            "Ready",
            "Unknown",
            "Unspecified",
            "actor state not reported",
        )],
    }
}

/// The uid of the actor as Substrate has it now.
async fn actor_uid(control: &dyn Control, atespace: &str, name: &str) -> Result<String, Status> {
    Ok(control
        .get_actor(ateapi::GetActorRequest {
            actor: Some(ateapi::ObjectRef {
                atespace: atespace.to_string(),
                name: name.to_string(),
            }),
        })
        .await?
        .metadata
        .map(|m| m.uid)
        .unwrap_or_default())
}

/// The resume guard: the actor the bundle is bound to, not a later one of
/// the same name.
fn resume_guard(uid: String) -> ateapi::resume_actor_request::Options {
    ateapi::resume_actor_request::Options {
        uid,
        ..Default::default()
    }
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

/// Driver-specific validation applied before `CreateSandbox`, so the
/// gateway gets a typed error before any platform state is touched.
fn validate_substrate_sandbox(
    sandbox: &DriverSandbox,
    config: &SubstrateComputeConfig,
) -> Result<(), Status> {
    let spec = sandbox
        .spec
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("sandbox.spec is required"))?;
    let template = spec
        .template
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("sandbox.spec.template is required"))?;
    if template.image.trim().is_empty() {
        return Err(Status::invalid_argument(
            "sandbox.spec.template.image is required",
        ));
    }
    // ate-api-server rejects an unpinned image at CreateActorTemplate; the
    // check here saves the round trip.
    if !template.image.contains("@sha256:") {
        return Err(Status::invalid_argument(
            "Substrate sandbox images must be pinned by digest (image@sha256:<digest>)",
        ));
    }
    if spec
        .resource_requirements
        .as_ref()
        .is_some_and(|r| r.gpu.is_some())
    {
        return Err(Status::failed_precondition(
            "the substrate driver does not allocate GPUs",
        ));
    }
    if template.user_namespaces == Some(true) {
        return Err(Status::failed_precondition(
            "the substrate driver does not run sandboxes in a user namespace",
        ));
    }
    if !template.agent_socket_path.trim().is_empty() {
        return Err(Status::failed_precondition(
            "the substrate driver does not support template.agent_socket_path",
        ));
    }
    if template
        .platform_config
        .as_ref()
        .is_some_and(|config| !config.fields.is_empty())
    {
        return Err(Status::failed_precondition(
            "the substrate driver does not support template.platform_config",
        ));
    }
    // Every bundle names this uid and gid, and the sandbox runs the workload
    // as them whatever the policy says. The gateway takes workload_identity
    // from the sandbox's own policy and then puts the effective policy in
    // the spec, so a global policy shows only there.
    let identity = spec.workload_identity.as_ref();
    let process = spec.policy.as_ref().and_then(|p| p.process.as_ref());
    for (field, selector) in [
        ("run_as_user", identity.map_or("", |i| i.user.trim())),
        ("run_as_group", identity.map_or("", |i| i.group.trim())),
        ("run_as_user", process.map_or("", |p| p.run_as_user.trim())),
        (
            "run_as_group",
            process.map_or("", |p| p.run_as_group.trim()),
        ),
    ] {
        if selector
            .parse::<u32>()
            .is_ok_and(|id| id != bundle::SANDBOX_UID)
        {
            return Err(Status::failed_precondition(format!(
                "the substrate driver runs the workload as {0}:{0}; the policy's {field} is {selector}",
                bundle::SANDBOX_UID
            )));
        }
    }
    // The limits are the size of the micro-VM. An actor template has no
    // field for a request.
    if let Some(resources) = template.resources.as_ref() {
        if !resources.cpu_request.trim().is_empty() {
            return Err(Status::failed_precondition(
                "the substrate driver does not support resources.requests.cpu",
            ));
        }
        if !resources.memory_request.trim().is_empty() {
            return Err(Status::failed_precondition(
                "the substrate driver does not support resources.requests.memory",
            ));
        }
    }
    template::resources_for(sandbox, config)
        .map_err(|err| Status::invalid_argument(err.to_string()))?;
    Ok(())
}

/// The events one poll owes the gateway: a deleted event for each sandbox of
/// `prior` that `current` lacks, then a sandbox event for each new or changed
/// one.
fn watch_events(
    prior: &HashMap<String, DriverSandbox>,
    current: &HashMap<String, DriverSandbox>,
) -> Vec<WatchSandboxesEvent> {
    let deleted = prior
        .keys()
        .filter(|id| !current.contains_key(*id))
        .map(|id| {
            watch_sandboxes_event::Payload::Deleted(WatchSandboxesDeletedEvent {
                sandbox_id: id.clone(),
            })
        });
    let changed = current
        .iter()
        .filter(|(id, sandbox)| prior.get(*id) != Some(*sandbox))
        .map(|(_, sandbox)| {
            watch_sandboxes_event::Payload::Sandbox(WatchSandboxesSandboxEvent {
                sandbox: Some(sandbox.clone()),
            })
        });
    deleted
        .chain(changed)
        .map(|payload| WatchSandboxesEvent {
            payload: Some(payload),
        })
        .collect()
}

/// True when the watch stream's receiver went away during the poll interval.
async fn sleep_or_closed<T>(tx: &mpsc::Sender<T>) -> bool {
    tokio::select! {
        () = tx.closed() => true,
        () = tokio::time::sleep(WATCH_POLL_INTERVAL) => false,
    }
}

/// Every actor in one atespace. `ListActors` pages at the server's cap and
/// may return an empty page with a continuation token, so it is walked to
/// the end.
async fn list_atespace_actors(
    control: &dyn Control,
    atespace: &str,
) -> Result<Vec<ateapi::Actor>, Status> {
    let mut actors = Vec::new();
    let mut page_token = String::new();
    loop {
        let resp = control
            .list_actors(ateapi::ListActorsRequest {
                atespace: atespace.to_string(),
                options: Some(ateapi::ListOptions {
                    page_size: LIST_PAGE_SIZE,
                    page_token: page_token.clone(),
                }),
            })
            .await?;
        actors.extend(resp.actors);
        if resp.next_page_token.is_empty() {
            return Ok(actors);
        }
        page_token = resp.next_page_token;
    }
}

/// The actors of `oshl-` templates: this driver's, and for the half minute
/// a golden snapshot takes, the reconciler's golden actor too. The gateway
/// drops an id it does not know.
async fn list_driver_actors(
    control: &dyn Control,
    atespace: &str,
) -> Result<Vec<ateapi::Actor>, Status> {
    let mut actors = list_atespace_actors(control, atespace).await?;
    actors.retain(|a| {
        a.actor_template
            .as_ref()
            .is_some_and(|t| t.name.starts_with(template::NAME_PREFIX))
    });
    Ok(actors)
}

#[tonic::async_trait]
impl ComputeDriver for SubstrateComputeDriver {
    type WatchSandboxesStream = WatchStream;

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
            default_image: self.config.default_image.clone(),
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
        validate_substrate_sandbox(&sandbox, &self.config)?;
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
                    atespace: self.config.atespace.clone(),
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
                &self.names().await,
                &self.stopped_set(),
            )),
        }))
    }

    async fn list_sandboxes(
        &self,
        _request: Request<ListSandboxesRequest>,
    ) -> Result<Response<ListSandboxesResponse>, Status> {
        let actors = list_driver_actors(&*self.control, &self.config.atespace).await?;
        let names = self.names().await;
        let stopped = self.stopped_set();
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
        validate_substrate_sandbox(&sandbox, &self.config)?;
        let actor_name = require_actor_name(&sandbox.id, &sandbox.name)?;
        let launch_authentication = sandbox
            .spec
            .as_ref()
            .map(|s| s.launch_authentication.clone())
            .unwrap_or_default();
        require_launch_authentication(&launch_authentication)?;
        let atespace = self.config.atespace.clone();

        let template_name =
            template::name_for(&sandbox, &self.config).map_err(SubstrateDriverError::from)?;

        let control = &*self.control;
        template::ensure_ready(control, &template_name, &atespace, &sandbox, &self.config)
            .await
            .map_err(SubstrateDriverError::from)?;

        let actor_ref = ateapi::ObjectRef {
            atespace: atespace.clone(),
            name: actor_name.clone(),
        };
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
        let existing = actor.actor_template.map(|t| t.name).unwrap_or_default();
        if existing != template_name {
            return Err(Status::already_exists(format!(
                "actor {actor_name} exists with template {existing}, not {template_name}"
            )));
        }
        let actor_uid = actor.metadata.map(|m| m.uid).unwrap_or_default();
        // Before the first resume: the egress caches a missing policy.
        if !self.config.egress_rules.is_empty() {
            let policy = |metadata| ateapi::EgressPolicy {
                metadata: Some(metadata),
                rules: self.config.egress_rules.clone(),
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
                // A retried create: the policy of the first try gets the
                // rules of this one. An update needs the uid and the version.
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
        }
        self.store_bundle(&actor_name, &sandbox, &launch_authentication, &actor_uid)
            .await?;
        self.mark_stopped(&actor_name, false)?;
        control
            .resume_actor(ateapi::ResumeActorRequest {
                actor: Some(actor_ref),
                options: Some(resume_guard(actor_uid)),
            })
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
        let uid = actor_uid(&*self.control, &self.config.atespace, &actor_name).await?;
        if let Some(sandbox) = &req.sandbox {
            self.store_bundle(&actor_name, sandbox, launch_authentication, &uid)
                .await?;
        }
        self.mark_stopped(&actor_name, false)?;
        let resumed = self
            .control
            .resume_actor(ateapi::ResumeActorRequest {
                actor: Some(ateapi::ObjectRef {
                    atespace: self.config.atespace.clone(),
                    name: actor_name.clone(),
                }),
                options: Some(resume_guard(uid)),
            })
            .await;
        if let Err(status) = resumed {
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
                    atespace: self.config.atespace.clone(),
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
        self.mark_stopped(&actor_name, false)?;
        Ok(Response::new(DeleteSandboxResponse { deleted }))
    }

    async fn watch_sandboxes(
        &self,
        _request: Request<WatchSandboxesRequest>,
    ) -> Result<Response<Self::WatchSandboxesStream>, Status> {
        // ateapi.Control has no streaming watch RPC; this materialises one by
        // polling ListActors and diffing snapshots.
        let (tx, rx) = mpsc::channel(WATCH_CHANNEL_BUFFER);
        let driver = self.clone();
        // Here and not in the task: a delete can end before the task runs.
        let mut deleting = self.deleting.subscribe();
        let mut closing = self.closing.subscribe();
        let poll = async move {
            let atespace = driver.config.atespace.clone();
            let mut prior: HashMap<String, DriverSandbox> = HashMap::new();
            loop {
                if tx.is_closed() {
                    return;
                }
                let actors = match list_driver_actors(&*driver.control, &atespace).await {
                    Ok(actors) => actors,
                    Err(status) => {
                        tracing::warn!(?status, "ListActors poll failed; retrying");
                        if sleep_or_closed(&tx).await {
                            return;
                        }
                        continue;
                    }
                };
                let names = driver.names().await;
                let stopped = driver.stopped_set();
                for a in &actors {
                    let name = a
                        .metadata
                        .as_ref()
                        .map(|m| m.name.clone())
                        .unwrap_or_default();
                    let running =
                        a.status.as_ref().map(|s| s.state()) == Some(ateapi::ActorState::Running);
                    if running && stopped.contains(&name) {
                        tokio::spawn(driver.clone().suspend_again(name));
                    }
                }
                let current: HashMap<String, DriverSandbox> = actors
                    .iter()
                    .map(|a| {
                        let sandbox = actor_to_driver_sandbox(a, &names, &stopped);
                        (sandbox.id.clone(), sandbox)
                    })
                    .collect();

                loop {
                    match deleting.try_recv() {
                        Ok(id) => {
                            prior.entry(id.clone()).or_insert_with(|| DriverSandbox {
                                id,
                                ..Default::default()
                            });
                        }
                        Err(broadcast::error::TryRecvError::Lagged(missed)) => {
                            tracing::warn!(missed, "the watch loop missed deleted sandboxes");
                        }
                        Err(_) => break,
                    }
                }
                for evt in watch_events(&prior, &current) {
                    if tx.send(Ok(evt)).await.is_err() {
                        return;
                    }
                }
                prior = current;
                if sleep_or_closed(&tx).await {
                    return;
                }
            }
        };
        tokio::spawn(async move {
            tokio::select! {
                () = poll => {}
                _ = closing.wait_for(|closing| *closing) => {}
            }
        });

        let stream: WatchStream = Box::pin(ReceiverStream::new(rx));
        Ok(Response::new(stream))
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
                    name: self.config.atespace.clone(),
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
                        name: self.config.atespace.clone(),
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
mod tests {
    use super::*;

    /// A driver on an empty bundle store and a fake Substrate; the directory
    /// lives as long as it.
    fn driver(config: SubstrateComputeConfig) -> (tempfile::TempDir, SubstrateComputeDriver) {
        let dir = tempfile::tempdir().unwrap();
        let store = launch::BundleStore::open(dir.path().to_path_buf()).unwrap();
        let control = Arc::new(fake::FakeControl::default());
        (
            dir,
            SubstrateComputeDriver::new(config, control, Arc::new(store)),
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
    async fn capabilities_name_the_driver_and_its_extension() {
        use openshell_core::extension_protocol::{ExtensionFamily, gateway_metadata};
        let (_dir, driver) = driver(SubstrateComputeConfig::default());
        let caps = driver
            .get_capabilities(Request::new(GetCapabilitiesRequest {
                gateway: Some(gateway_metadata(ExtensionFamily::Compute)),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(caps.driver_name, "substrate");
        assert_eq!(
            caps.extension.unwrap().supported_capabilities,
            [ExtensionFamily::Compute.contract_capability()]
        );
        assert!(caps.resource_capabilities.is_some());
        assert!(caps.resource_admission_policy.starts_with("v1:"));
        assert_eq!(caps.default_image, "");
    }

    #[tokio::test]
    async fn capabilities_carry_the_configured_default_image() {
        use openshell_core::extension_protocol::{ExtensionFamily, gateway_metadata};
        let (_dir, driver) = driver(SubstrateComputeConfig {
            default_image: "registry.example/runtime@sha256:d".to_string(),
            ..Default::default()
        });
        let caps = driver
            .get_capabilities(Request::new(GetCapabilitiesRequest {
                gateway: Some(gateway_metadata(ExtensionFamily::Compute)),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(caps.default_image, "registry.example/runtime@sha256:d");
    }

    #[test]
    fn validate_rejects_what_substrate_cannot_run() {
        use openshell_core::proto::compute::v1::{
            DriverResourceRequirements, DriverSandboxSpec, DriverSandboxTemplate,
            GpuResourceRequirements, ResourceRequirements, WorkloadIdentityRequest,
        };
        use openshell_core::proto::sandbox::v1::{ProcessPolicy, SandboxPolicy};
        use tonic::Code;
        let config = SubstrateComputeConfig::default();
        let sandbox = |image: &str, edit: fn(&mut DriverSandboxSpec)| {
            let mut spec = DriverSandboxSpec {
                template: Some(DriverSandboxTemplate {
                    image: image.to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            edit(&mut spec);
            DriverSandbox {
                spec: Some(spec),
                ..Default::default()
            }
        };
        assert!(validate_substrate_sandbox(&sandbox("img@sha256:abc", |_| {}), &config).is_ok());
        // The one name the gateway accepts, and the uid of every bundle.
        for selector in ["sandbox", "65532"] {
            let mut sb = sandbox("img@sha256:abc", |_| {});
            sb.spec.as_mut().unwrap().workload_identity = Some(WorkloadIdentityRequest {
                user: selector.to_string(),
                group: selector.to_string(),
            });
            assert!(
                validate_substrate_sandbox(&sb, &config).is_ok(),
                "{selector}"
            );
        }
        // Each refusal names what it refuses.
        for (code, what, sb) in [
            (
                Code::InvalidArgument,
                "pinned by digest",
                sandbox("img:latest", |_| {}),
            ),
            (
                Code::FailedPrecondition,
                "GPUs",
                sandbox("img@sha256:abc", |s| {
                    s.resource_requirements = Some(ResourceRequirements {
                        gpu: Some(GpuResourceRequirements::default()),
                    })
                }),
            ),
            (
                Code::FailedPrecondition,
                "user namespace",
                sandbox("img@sha256:abc", |s| {
                    s.template.as_mut().unwrap().user_namespaces = Some(true)
                }),
            ),
            (
                Code::FailedPrecondition,
                "template.agent_socket_path",
                sandbox("img@sha256:abc", |s| {
                    s.template.as_mut().unwrap().agent_socket_path = "/run/agent.sock".to_string()
                }),
            ),
            (
                Code::FailedPrecondition,
                "template.platform_config",
                sandbox("img@sha256:abc", |s| {
                    s.template.as_mut().unwrap().platform_config = Some(prost_types::Struct {
                        fields: [("runtime_class_name".to_string(), Default::default())].into(),
                    })
                }),
            ),
            (
                Code::FailedPrecondition,
                "run_as_user is 1000",
                sandbox("img@sha256:abc", |s| {
                    s.workload_identity = Some(WorkloadIdentityRequest {
                        user: "1000".to_string(),
                        group: "sandbox".to_string(),
                    })
                }),
            ),
            (
                Code::FailedPrecondition,
                "run_as_group is 1000",
                sandbox("img@sha256:abc", |s| {
                    s.workload_identity = Some(WorkloadIdentityRequest {
                        user: "65532".to_string(),
                        group: "1000".to_string(),
                    })
                }),
            ),
            // A global policy is in the spec's policy only.
            (
                Code::FailedPrecondition,
                "run_as_user is 1000",
                sandbox("img@sha256:abc", |s| {
                    s.policy = Some(SandboxPolicy {
                        process: Some(ProcessPolicy {
                            run_as_user: "1000".to_string(),
                            run_as_group: String::new(),
                        }),
                        ..Default::default()
                    })
                }),
            ),
            (
                Code::FailedPrecondition,
                "run_as_group is 1000",
                sandbox("img@sha256:abc", |s| {
                    s.policy = Some(SandboxPolicy {
                        process: Some(ProcessPolicy {
                            run_as_user: "sandbox".to_string(),
                            run_as_group: "1000".to_string(),
                        }),
                        ..Default::default()
                    })
                }),
            ),
            (
                Code::FailedPrecondition,
                "resources.requests.cpu",
                sandbox("img@sha256:abc", |s| {
                    s.template.as_mut().unwrap().resources = Some(DriverResourceRequirements {
                        cpu_request: "500m".to_string(),
                        cpu_limit: "1".to_string(),
                        ..Default::default()
                    })
                }),
            ),
            (
                Code::FailedPrecondition,
                "resources.requests.memory",
                sandbox("img@sha256:abc", |s| {
                    s.template.as_mut().unwrap().resources = Some(DriverResourceRequirements {
                        memory_request: "256Mi".to_string(),
                        ..Default::default()
                    })
                }),
            ),
        ] {
            let status = validate_substrate_sandbox(&sb, &config).unwrap_err();
            assert_eq!(status.code(), code, "{what}: {status}");
            assert!(status.message().contains(what), "{what}: {status}");
        }
    }

    // The gateway derives SandboxPhase from these (openshell-server
    // compute/mod.rs: derive_phase, is_terminal_failure_reason).
    #[test]
    fn actor_state_conditions_follow_the_gateway_phase_rules() {
        use ateapi::ActorState::{
            Crashed, Deleting, Resuming, Reverting, Running, Suspended, Suspending, Unspecified,
        };
        use openshell_core::driver_utils::{CONDITION_EXITED, CONDITION_STOPPED};
        // is_terminal_failure_reason's allowlist, lower-cased as it compares.
        const TRANSIENT: [&str; 8] = [
            "reconcilererror",
            "dependenciesnotready",
            "supervisornotconnected",
            "starting",
            "containerstarting",
            "containercreated",
            "healthcheckstarting",
            "inspectfailed",
        ];

        let states: Vec<ateapi::ActorState> = (0..)
            .map_while(|i| ateapi::ActorState::try_from(i).ok())
            .collect();
        assert_eq!(
            states.len(),
            8,
            "a new ActorState needs a row in the match below"
        );

        for (state, gateway_stopped) in states.iter().flat_map(|s| [(*s, true), (*s, false)]) {
            let conds = actor_state_conditions(state, gateway_stopped, "");
            let has = |t: &str, s: &str| conds.iter().any(|c| c.r#type == t && c.status == s);
            let reason = |r: &str| conds.iter().any(|c| c.r#type == "Ready" && c.reason == r);
            for c in conds
                .iter()
                .filter(|c| c.r#type == "Ready" && c.status == "False")
            {
                let transient = TRANSIENT.contains(&c.reason.to_ascii_lowercase().as_str());
                let meant_as_error = c.reason == CONDITION_EXITED || c.reason == CONDITION_STOPPED;
                assert!(
                    transient || meant_as_error,
                    "{state:?}: Ready=False/{} would be a sticky Error",
                    c.reason
                );
            }
            match state {
                // A gateway stop holds whatever Substrate does with the actor.
                Running | Resuming | Reverting | Suspended if gateway_stopped => {
                    assert!(
                        has("Suspended", "True") && !has("Ready", "True"),
                        "{state:?}"
                    );
                }
                // The stop in flight the gateway's recovery looks for.
                Suspending if gateway_stopped => {
                    assert!(
                        conds.iter().any(|c| c.r#type == "Suspended"
                            && c.status == "False"
                            && c.reason == "PodTerminating"),
                        "{state:?}"
                    );
                }
                Running => assert!(has("Ready", "True")),
                // Substrate's own suspension keeps the gateway waiting, with
                // the credentials valid; the gateway's is a stop.
                Suspending | Suspended => {
                    assert!(
                        reason("DependenciesNotReady") && !has("Suspended", "True"),
                        "{state:?}"
                    );
                }
                // Nothing here may move a record the gateway holds Stopped.
                Resuming | Reverting => {
                    assert!(reason(REASON_STARTING) && conds.len() == 1, "{state:?}");
                }
                Crashed => assert!(reason(CONDITION_EXITED)),
                Deleting | Unspecified => {
                    assert!(
                        !has("Ready", "True") && !has("Suspended", "True"),
                        "{state:?}"
                    );
                }
            }
        }
    }

    fn actor(name: &str) -> ateapi::Actor {
        ateapi::Actor {
            metadata: Some(ateapi::ResourceMetadata {
                name: name.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn watch_events_report_a_deleted_sandbox_no_poll_saw() {
        let listed = actor_to_driver_sandbox(&actor("listed"), &HashMap::new(), &HashSet::new());
        // What the watch loop holds once delete_sandbox named both.
        let named = |id: &str| DriverSandbox {
            id: id.to_string(),
            ..Default::default()
        };
        let prior = HashMap::from([
            ("listed".to_string(), named("listed")),
            ("gone".to_string(), named("gone")),
        ]);
        let current = HashMap::from([("listed".to_string(), listed.clone())]);

        let events = watch_events(&prior, &current);
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(matches!(
            &events[0].payload,
            Some(watch_sandboxes_event::Payload::Deleted(d)) if d.sandbox_id == "gone"
        ));
        assert!(matches!(
            &events[1].payload,
            Some(watch_sandboxes_event::Payload::Sandbox(s)) if s.sandbox.as_ref() == Some(&listed)
        ));
    }

    #[tokio::test]
    async fn reap_orphans_removes_bundles_and_marks_of_missing_actors() {
        let dir = tempfile::tempdir().unwrap();
        let store = launch::BundleStore::open(dir.path().to_path_buf()).unwrap();
        for name in ["kept", "gone"] {
            store.put(name, launch::test_bundle()).await.unwrap();
            store.set_stopped(name, true).unwrap();
        }
        let removed = reap_orphans(&store, &HashSet::from(["kept".to_string()]))
            .await
            .unwrap();
        assert_eq!(removed, ["gone"]);
        assert!(store.get("kept").await.is_some() && store.get("gone").await.is_none());
        let reopened = launch::BundleStore::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(reopened.stopped(), &HashSet::from(["kept".to_string()]));
    }
}
