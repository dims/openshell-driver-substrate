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
use std::future::Future;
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
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_stream::{Stream, wrappers::ReceiverStream};
use tonic::metadata::MetadataValue;
use tonic::service::{Interceptor, interceptor::InterceptedService};
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Response, Status};

/// Tonic interceptor that injects `Authorization: Bearer <jwt>` on every
/// outbound RPC. A `None` token makes the interceptor a no-op, so the same
/// type covers both the authenticated and the plaintext-dev path.
#[derive(Clone)]
pub struct AuthInterceptor {
    bearer: Option<Arc<String>>,
}

impl std::fmt::Debug for AuthInterceptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthInterceptor")
            .field("bearer", &self.bearer.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Interceptor for AuthInterceptor {
    fn call(&mut self, mut req: Request<()>) -> Result<Request<()>, Status> {
        if let Some(token) = self.bearer.as_deref() {
            let header: MetadataValue<_> = format!("Bearer {token}")
                .parse()
                .map_err(|_| Status::internal("bearer token is not a valid HTTP header"))?;
            req.metadata_mut().insert("authorization", header);
        }
        Ok(req)
    }
}

/// Concrete client type used by every `ateapi.Control` call site.
pub type ControlClient =
    ateapi::control_client::ControlClient<InterceptedService<Channel, AuthInterceptor>>;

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

/// Generated tonic client for Substrate's `ateapi.Control` service. The
/// proto lives at `proto/ateapi.proto` (vendored from
/// `agent-substrate/substrate`); `build.rs` compiles it at build time.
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
pub mod fragment;
pub mod launch;
pub mod template;

const DRIVER_NAME: &str = "substrate";

/// Static configuration for the Substrate driver, populated from CLI
/// flags / env vars in `main.rs`.
#[derive(Debug, Clone)]
pub struct SubstrateComputeConfig {
    /// gRPC endpoint of Substrate's `ate-api-server` (e.g.
    /// `127.0.0.1:8080` when port-forwarded).
    pub api_endpoint: String,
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
    /// Path to the CA bundle used to verify `ate-api-server`'s
    /// certificate. Set to dial `https://`; unset dials plaintext
    /// (development only).
    pub api_tls_ca_path: Option<std::path::PathBuf>,
    /// Optional mTLS client certificate. Pair with `api_client_key_path`.
    pub api_client_cert_path: Option<std::path::PathBuf>,
    /// Optional mTLS client private key.
    pub api_client_key_path: Option<std::path::PathBuf>,
    /// Optional TLS server-name override for the `ate-api-server`
    /// certificate. Derived from `api_endpoint`'s host when unset.
    pub api_tls_server_name: Option<String>,
    /// Path to a bearer token file (e.g. a projected Kubernetes
    /// ServiceAccount token), read each time a client is built, so rotated
    /// tokens are picked up without a driver restart. Unset disables
    /// bearer auth.
    pub api_bearer_token_path: Option<std::path::PathBuf>,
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
            api_endpoint: String::from("127.0.0.1:8080"),
            atespace: String::from("default"),
            worker_selector: BTreeMap::from([(
                String::from("workload"),
                String::from("openshell-microvm"),
            )]),
            default_cpu_millicores: 1000,
            default_memory_bytes: 1 << 30,
            template_ready_timeout_secs: 180,
            api_tls_ca_path: None,
            api_client_cert_path: None,
            api_client_key_path: None,
            api_tls_server_name: None,
            api_bearer_token_path: None,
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
    #[error("failed to connect to Substrate ate-api-server at {endpoint}: {source}")]
    Connect {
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
            SubstrateDriverError::Connect { .. } => Status::unavailable(err.to_string()),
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

/// Driver entry point. Holds the resolved config and a lazily-connected
/// `ateapi.Control` client (tonic's `Channel` is cheap to clone and
/// multiplexes RPCs, so it is dialed once and reused).
#[derive(Clone)]
pub struct SubstrateComputeDriver {
    config: Arc<SubstrateComputeConfig>,
    channel: Arc<Mutex<Option<Channel>>>,
    /// Where the launch endpoint reads from.
    bundles: Arc<launch::BundleStore>,
    /// The actors the gateway stopped or suspended, marked before the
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
    pub fn new(config: SubstrateComputeConfig, bundles: Arc<launch::BundleStore>) -> Self {
        Self {
            config: Arc::new(config),
            channel: Arc::new(Mutex::new(None)),
            stopped: Arc::new(std::sync::Mutex::new(bundles.stopped().clone())),
            bundles,
            locks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            deleting: broadcast::channel(DELETING_CHANNEL_BUFFER).0,
        }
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

    /// Dial (or reuse) the `ate-api-server` channel and return a fresh
    /// `Control` client. Callers get a new client handle per call because
    /// tonic clients hold an exclusive `&mut` to the channel during an
    /// RPC; cloning the channel itself is cheap.
    pub async fn control_client(&self) -> Result<ControlClient, SubstrateDriverError> {
        let auth = self.load_auth_interceptor().await?;

        {
            let guard = self.channel.lock().await;
            if let Some(ch) = guard.as_ref() {
                return Ok(ateapi::control_client::ControlClient::with_interceptor(
                    ch.clone(),
                    auth,
                ));
            }
        }

        let mut guard = self.channel.lock().await;
        if let Some(ch) = guard.as_ref() {
            return Ok(ateapi::control_client::ControlClient::with_interceptor(
                ch.clone(),
                auth,
            ));
        }

        let endpoint_str = self.config.api_endpoint.clone();
        let tls = self.load_tls_config().await?;
        let scheme = if tls.is_some() { "https" } else { "http" };
        let endpoint = format!("{scheme}://{endpoint_str}");
        let mut ep = Endpoint::from_shared(endpoint).map_err(|source| {
            SubstrateDriverError::InvalidEndpoint {
                endpoint: endpoint_str.clone(),
                source,
            }
        })?;
        if let Some(tls_cfg) = tls {
            ep = ep
                .tls_config(tls_cfg)
                .map_err(|source| SubstrateDriverError::Connect {
                    endpoint: endpoint_str.clone(),
                    source,
                })?;
        }
        let channel = ep
            .connect()
            .await
            .map_err(|source| SubstrateDriverError::Connect {
                endpoint: endpoint_str,
                source,
            })?;

        let client = ateapi::control_client::ControlClient::with_interceptor(channel.clone(), auth);
        *guard = Some(channel);
        Ok(client)
    }

    async fn load_auth_interceptor(&self) -> Result<AuthInterceptor, SubstrateDriverError> {
        let Some(path) = self.config.api_bearer_token_path.as_ref() else {
            return Ok(AuthInterceptor { bearer: None });
        };
        let raw = tokio::fs::read_to_string(path).await.map_err(|source| {
            SubstrateDriverError::CredentialFile {
                path: path.display().to_string(),
                source,
            }
        })?;
        // Kubernetes projected SA tokens carry a trailing newline that
        // bearer-token validators reject; strip it once here.
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(SubstrateDriverError::CredentialFile {
                path: path.display().to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "bearer token file is empty",
                ),
            });
        }
        Ok(AuthInterceptor {
            bearer: Some(Arc::new(trimmed.to_string())),
        })
    }

    async fn load_tls_config(
        &self,
    ) -> Result<Option<tonic::transport::ClientTlsConfig>, SubstrateDriverError> {
        let cfg = &self.config;
        let Some(ca_path) = cfg.api_tls_ca_path.as_ref() else {
            if cfg.api_client_cert_path.is_some()
                || cfg.api_client_key_path.is_some()
                || cfg.api_tls_server_name.is_some()
            {
                return Err(SubstrateDriverError::CredentialFile {
                    path: String::from("api_tls_ca_path"),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "a client certificate or a TLS server name needs api_tls_ca_path; without it the driver dials plaintext",
                    ),
                });
            }
            return Ok(None);
        };
        let ca_pem = tokio::fs::read(ca_path).await.map_err(|source| {
            SubstrateDriverError::CredentialFile {
                path: ca_path.display().to_string(),
                source,
            }
        })?;
        let mut tls = tonic::transport::ClientTlsConfig::new()
            .ca_certificate(tonic::transport::Certificate::from_pem(ca_pem));

        match (
            cfg.api_client_cert_path.as_ref(),
            cfg.api_client_key_path.as_ref(),
        ) {
            (Some(cert), Some(key)) => {
                let cert_pem = tokio::fs::read(cert).await.map_err(|source| {
                    SubstrateDriverError::CredentialFile {
                        path: cert.display().to_string(),
                        source,
                    }
                })?;
                let key_pem = tokio::fs::read(key).await.map_err(|source| {
                    SubstrateDriverError::CredentialFile {
                        path: key.display().to_string(),
                        source,
                    }
                })?;
                tls = tls.identity(tonic::transport::Identity::from_pem(cert_pem, key_pem));
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(SubstrateDriverError::CredentialFile {
                    path: String::from("api_client_cert_path + api_client_key_path"),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "both mTLS client cert and key must be set together",
                    ),
                });
            }
            (None, None) => {}
        }
        if let Some(name) = cfg.api_tls_server_name.as_deref() {
            tls = tls.domain_name(name);
        }
        Ok(Some(tls))
    }

    /// Stop and suspend both end with the actor SUSPENDED and its snapshot
    /// in durable storage. A CRASHED actor cannot be checkpointed; RevertActor
    /// puts it back at its last snapshot instead, which is the gateway's
    /// Error, Stop, Start recovery. The mark goes on before the RPC, so a
    /// stop cut in flight reads as Stopped.
    async fn checkpoint(&self, actor_name: String) -> Result<(), Status> {
        let lock = self.actor_lock(&actor_name);
        let _held = lock.lock().await;
        let mut client = self.control_client().await?;
        let actor = ateapi::ObjectRef {
            atespace: self.config.atespace.clone(),
            name: actor_name,
        };
        let state = client
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor.clone()),
            })
            .await?
            .into_inner()
            .status
            .unwrap_or_default()
            .state();
        self.mark_stopped(&actor.name, true)?;
        if state == ateapi::ActorState::Crashed {
            client
                .revert_actor(ateapi::RevertActorRequest {
                    actor: Some(actor.clone()),
                    ..Default::default()
                })
                .await?;
        } else {
            client
                .suspend_actor(ateapi::SuspendActorRequest {
                    actor: Some(actor.clone()),
                    options: Some(ateapi::SuspendOptions {
                        mode: ateapi::DurabilityMode::Synchronous as i32,
                        ..Default::default()
                    }),
                })
                .await?;
        }
        Ok(())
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
        let Ok(mut client) = self.control_client().await else {
            return;
        };
        let actor = ateapi::ObjectRef {
            atespace: self.config.atespace.clone(),
            name: name.clone(),
        };
        let running = client
            .get_actor(ateapi::GetActorRequest {
                actor: Some(actor.clone()),
            })
            .await
            .map(|a| {
                a.into_inner().status.unwrap_or_default().state() == ateapi::ActorState::Running
            })
            .unwrap_or(false);
        if !running {
            return;
        }
        tracing::info!(%name, "actor resumed behind the gateway's stop; suspending it again");
        if let Err(status) = client
            .suspend_actor(ateapi::SuspendActorRequest {
                actor: Some(actor),
                options: Some(ateapi::SuspendOptions {
                    mode: ateapi::DurabilityMode::Synchronous as i32,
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
        let mut client = self.control_client().await?;
        let live: HashSet<String> = list_driver_actors(&mut client, &self.config.atespace)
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
        conditions: actor_state_conditions(state, gateway_stopped),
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
/// condition at all. `Bootstrapping=True` lets a Stopped sandbox start
/// again. A crashed actor is a deliberate Error: it needs `RevertActor`.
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
        Resuming => vec![
            condition(
                "Bootstrapping",
                "True",
                "Resuming",
                "actor is being restored",
            ),
            condition("Ready", "False", REASON_STARTING, "actor is being restored"),
        ],
        Reverting => vec![
            condition(
                "Bootstrapping",
                "True",
                "Reverting",
                "actor is reverting to its snapshot",
            ),
            condition(
                "Ready",
                "False",
                REASON_STARTING,
                "actor is reverting to its snapshot",
            ),
        ],
        Crashed => vec![condition(
            "Ready",
            "False",
            CONDITION_EXITED,
            "actor crashed; it needs RevertActor before it can start",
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
async fn actor_uid(
    client: &mut ControlClient,
    atespace: &str,
    name: &str,
) -> Result<String, Status> {
    Ok(client
        .get_actor(ateapi::GetActorRequest {
            actor: Some(ateapi::ObjectRef {
                atespace: atespace.to_string(),
                name: name.to_string(),
            }),
        })
        .await?
        .into_inner()
        .metadata
        .map(|m| m.uid)
        .unwrap_or_default())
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

type ListPage<'a> =
    Pin<Box<dyn Future<Output = Result<ateapi::ListActorsResponse, Status>> + Send + 'a>>;

/// The one `ateapi.Control` call the page walk needs, so the walk can be
/// tested without a server.
trait ListActors {
    fn list_actors_page(&mut self, req: ateapi::ListActorsRequest) -> ListPage<'_>;
}

impl ListActors for ControlClient {
    fn list_actors_page(&mut self, req: ateapi::ListActorsRequest) -> ListPage<'_> {
        Box::pin(async move { self.list_actors(req).await.map(Response::into_inner) })
    }
}

/// Every actor in one atespace. `ListActors` pages at the server's cap and
/// may return an empty page with a continuation token, so it is walked to
/// the end.
async fn list_atespace_actors(
    client: &mut impl ListActors,
    atespace: &str,
) -> Result<Vec<ateapi::Actor>, Status> {
    let mut actors = Vec::new();
    let mut page_token = String::new();
    loop {
        let resp = client
            .list_actors_page(ateapi::ListActorsRequest {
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
    client: &mut impl ListActors,
    atespace: &str,
) -> Result<Vec<ateapi::Actor>, Status> {
    let mut actors = list_atespace_actors(client, atespace).await?;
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
            COMPUTE_SUSPEND_RESUME, ExtensionFamily, extension_metadata, validate_gateway_metadata,
        };
        let extension = Some(extension_metadata(
            ExtensionFamily::Compute,
            "openshell-driver-substrate",
            env!("CARGO_PKG_VERSION"),
            // Suspend and resume are Substrate's own verbs.
            [COMPUTE_SUSPEND_RESUME.to_string()],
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
            // Limits go into the ActorTemplate; requests are ignored.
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
        let mut client = self.control_client().await?;
        let actor = client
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
            })?
            .into_inner();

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
        let mut client = self.control_client().await?;
        let actors = list_driver_actors(&mut client, &self.config.atespace).await?;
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

        let mut client = self.control_client().await?;
        template::ensure_ready(
            &mut client,
            &template_name,
            &atespace,
            &sandbox,
            &self.config,
        )
        .await
        .map_err(SubstrateDriverError::from)?;

        let actor_ref = ateapi::ObjectRef {
            atespace: atespace.clone(),
            name: actor_name.clone(),
        };
        match client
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
            Ok(_) => {}
            // A retried create finds its actor already there, and resuming it
            // is still the right next step. An actor of another template is
            // somebody else's.
            Err(status) if status.code() == tonic::Code::AlreadyExists => {
                let actor = client
                    .get_actor(ateapi::GetActorRequest {
                        actor: Some(actor_ref.clone()),
                    })
                    .await?
                    .into_inner();
                let existing = actor.actor_template.map(|t| t.name).unwrap_or_default();
                if existing != template_name {
                    return Err(Status::already_exists(format!(
                        "actor {actor_name} exists with template {existing}, not {template_name}"
                    )));
                }
            }
            Err(status) => return Err(status),
        }
        let actor_uid = actor_uid(&mut client, &atespace, &actor_name).await?;
        // Before the first resume: the egress caches a missing policy.
        if !self.config.egress_rules.is_empty() {
            match client
                .create_actor_egress_policy(ateapi::CreateActorEgressPolicyRequest {
                    actor: Some(actor_ref.clone()),
                    egress_policy: Some(ateapi::EgressPolicy {
                        metadata: Some(ateapi::ResourceMetadata {
                            atespace: atespace.clone(),
                            name: "default".to_string(),
                            ..Default::default()
                        }),
                        rules: self.config.egress_rules.clone(),
                    }),
                })
                .await
            {
                Ok(_) => {}
                Err(status) if status.code() == tonic::Code::AlreadyExists => {}
                Err(status) => return Err(status),
            }
        }
        self.store_bundle(&actor_name, &sandbox, &launch_authentication, &actor_uid)
            .await?;
        self.mark_stopped(&actor_name, false)?;
        client
            .resume_actor(ateapi::ResumeActorRequest {
                actor: Some(actor_ref),
                ..Default::default()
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
        let mut client = self.control_client().await?;
        if let Some(sandbox) = &req.sandbox {
            let uid = actor_uid(&mut client, &self.config.atespace, &actor_name).await?;
            self.store_bundle(&actor_name, sandbox, launch_authentication, &uid)
                .await?;
        }
        self.mark_stopped(&actor_name, false)?;
        let resumed = client
            .resume_actor(ateapi::ResumeActorRequest {
                actor: Some(ateapi::ObjectRef {
                    atespace: self.config.atespace.clone(),
                    name: actor_name.clone(),
                }),
                ..Default::default()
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
        request: Request<SuspendSandboxRequest>,
    ) -> Result<Response<SuspendSandboxResponse>, Status> {
        let actor_name = require_actor_name(&request.into_inner().sandbox, "")?;
        self.checkpoint(actor_name).await?;
        Ok(Response::new(SuspendSandboxResponse::default()))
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
        let mut client = self.control_client().await?;
        // Substrate deletes a running or a suspended actor alike. The
        // template stays: other actors may share it.
        let result = client
            .delete_actor(ateapi::DeleteActorRequest {
                actor: Some(ateapi::ObjectRef {
                    atespace: self.config.atespace.clone(),
                    name: actor_name.clone(),
                }),
                options: None,
            })
            .await;
        let deleted = match result {
            Ok(_) => true,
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
        tokio::spawn(async move {
            let atespace = driver.config.atespace.clone();
            let mut client: Option<ControlClient> = None;
            let mut prior: HashMap<String, DriverSandbox> = HashMap::new();
            let mut deleting = driver.deleting.subscribe();
            loop {
                if tx.is_closed() {
                    return;
                }
                // Dialed once, and again after a failed poll. A rebuilt client
                // also picks up a rotated bearer token.
                let c = match client.as_mut() {
                    Some(c) => c,
                    None => match driver.control_client().await {
                        Ok(c) => client.insert(c),
                        Err(err) => {
                            let _ = tx.send(Err(Status::from(err))).await;
                            return;
                        }
                    },
                };
                let actors = match list_driver_actors(c, &atespace).await {
                    Ok(actors) => actors,
                    Err(status) => {
                        tracing::warn!(?status, "ListActors poll failed; retrying");
                        client = None;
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
        });

        let stream: WatchStream = Box::pin(ReceiverStream::new(rx));
        Ok(Response::new(stream))
    }

    async fn ensure_workspace(
        &self,
        _request: Request<EnsureWorkspaceRequest>,
    ) -> Result<Response<EnsureWorkspaceResponse>, Status> {
        let mut client = self.control_client().await?;
        // A token granted on the atespace alone may not create one; look first.
        match client
            .get_atespace(ateapi::GetAtespaceRequest {
                atespace: Some(ateapi::ObjectRef {
                    name: self.config.atespace.clone(),
                    ..Default::default()
                }),
            })
            .await
        {
            Ok(_) => return Ok(Response::new(EnsureWorkspaceResponse {})),
            Err(status) if status.code() == tonic::Code::NotFound => {}
            Err(status) => return Err(status),
        }
        match client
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
            Ok(_) => {}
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

    /// A driver on an empty bundle store; the directory lives as long as it.
    fn driver(config: SubstrateComputeConfig) -> (tempfile::TempDir, SubstrateComputeDriver) {
        let dir = tempfile::tempdir().unwrap();
        let store = launch::BundleStore::open(dir.path().to_path_buf()).unwrap();
        (dir, SubstrateComputeDriver::new(config, Arc::new(store)))
    }

    #[tokio::test]
    async fn load_tls_config_none_when_unconfigured() {
        let (_dir, driver) = driver(SubstrateComputeConfig::default());
        assert!(driver.load_tls_config().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn auth_interceptor_none_when_no_token_path() {
        let (_dir, driver) = driver(SubstrateComputeConfig::default());
        let interceptor = driver.load_auth_interceptor().await.unwrap();
        assert!(interceptor.bearer.is_none());
    }

    #[tokio::test]
    async fn auth_interceptor_reads_and_trims_token_from_file() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        let mut f = std::fs::File::create(&token_path).unwrap();
        writeln!(f, "eyJhbGciOiJSUzI1NiJ9.payload.sig").unwrap();
        let (_dir, driver) = driver(SubstrateComputeConfig {
            api_bearer_token_path: Some(token_path),
            ..Default::default()
        });
        let interceptor = driver.load_auth_interceptor().await.unwrap();
        let token = interceptor.bearer.as_deref().unwrap();
        assert_eq!(token, "eyJhbGciOiJSUzI1NiJ9.payload.sig");
    }

    #[tokio::test]
    async fn auth_interceptor_rejects_empty_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        std::fs::write(&token_path, "   \n  \n").unwrap();
        let (_dir, driver) = driver(SubstrateComputeConfig {
            api_bearer_token_path: Some(token_path),
            ..Default::default()
        });
        let err = driver.load_auth_interceptor().await.unwrap_err();
        assert!(matches!(err, SubstrateDriverError::CredentialFile { .. }));
    }

    #[test]
    fn auth_interceptor_injects_bearer_header() {
        let mut interceptor = AuthInterceptor {
            bearer: Some(Arc::new("xyz".to_string())),
        };
        let req = interceptor.call(Request::new(())).unwrap();
        let value = req
            .metadata()
            .get("authorization")
            .expect("authorization header present");
        assert_eq!(value.to_str().unwrap(), "Bearer xyz");
    }

    #[test]
    fn auth_interceptor_noop_when_token_absent() {
        let mut interceptor = AuthInterceptor { bearer: None };
        let req = interceptor.call(Request::new(())).unwrap();
        assert!(req.metadata().get("authorization").is_none());
    }

    #[tokio::test]
    async fn load_tls_config_rejects_tls_settings_without_a_ca() {
        let (_dir, driver) = driver(SubstrateComputeConfig {
            api_tls_server_name: Some("api.ate-system.svc".to_string()),
            ..Default::default()
        });
        let err = driver.load_tls_config().await.unwrap_err();
        assert!(matches!(err, SubstrateDriverError::CredentialFile { .. }));
    }

    #[tokio::test]
    async fn load_tls_config_rejects_half_mtls_pair() {
        let (_dir, driver) = driver(SubstrateComputeConfig {
            api_tls_ca_path: Some("/nonexistent/ca.pem".into()),
            api_client_cert_path: Some("/nonexistent/cert.pem".into()),
            api_client_key_path: None,
            ..Default::default()
        });
        let err = driver.load_tls_config().await.unwrap_err();
        assert!(matches!(err, SubstrateDriverError::CredentialFile { .. }));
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
        assert!(caps.extension.is_some());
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
            DriverSandboxSpec, DriverSandboxTemplate, GpuResourceRequirements, ResourceRequirements,
        };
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
        for (what, sb) in [
            ("tag", sandbox("img:latest", |_| {})),
            (
                "gpu",
                sandbox("img@sha256:abc", |s| {
                    s.resource_requirements = Some(ResourceRequirements {
                        gpu: Some(GpuResourceRequirements::default()),
                    })
                }),
            ),
            (
                "user namespace",
                sandbox("img@sha256:abc", |s| {
                    s.template.as_mut().unwrap().user_namespaces = Some(true)
                }),
            ),
        ] {
            assert!(validate_substrate_sandbox(&sb, &config).is_err(), "{what}");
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
            let conds = actor_state_conditions(state, gateway_stopped);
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
                Resuming | Reverting => {
                    assert!(
                        has("Bootstrapping", "True") && !has("Suspended", "True"),
                        "{state:?}"
                    );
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

    struct Pages {
        pages: std::collections::VecDeque<ateapi::ListActorsResponse>,
        seen: Vec<(String, i32, String)>,
    }

    impl ListActors for Pages {
        fn list_actors_page(&mut self, req: ateapi::ListActorsRequest) -> ListPage<'_> {
            let options = req.options.unwrap_or_default();
            self.seen
                .push((req.atespace, options.page_size, options.page_token));
            let page = self
                .pages
                .pop_front()
                .expect("more pages requested than exist");
            Box::pin(async move { Ok(page) })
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
    async fn delete_sandbox_names_the_sandbox_to_the_watch_loops() {
        // Nothing listens on this port: the delete fails after the watch
        // loops were told.
        let (_dir, driver) = driver(SubstrateComputeConfig {
            api_endpoint: "127.0.0.1:1".to_string(),
            ..Default::default()
        });
        let mut deleting = driver.deleting.subscribe();
        let result = driver
            .delete_sandbox(Request::new(DeleteSandboxRequest {
                sandbox_id: "s1".to_string(),
                ..Default::default()
            }))
            .await;
        assert!(result.is_err());
        assert_eq!(deleting.try_recv().unwrap(), "s1");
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

    #[tokio::test]
    async fn list_atespace_actors_walks_every_page_and_scopes_the_atespace() {
        let mut pages = Pages {
            pages: vec![
                ateapi::ListActorsResponse {
                    actors: vec![actor("a")],
                    next_page_token: "p2".to_string(),
                },
                // An empty page with a continuation token is legal.
                ateapi::ListActorsResponse {
                    actors: vec![],
                    next_page_token: "p3".to_string(),
                },
                ateapi::ListActorsResponse {
                    actors: vec![actor("b")],
                    next_page_token: String::new(),
                },
            ]
            .into(),
            seen: Vec::new(),
        };
        let actors = list_atespace_actors(&mut pages, "ws").await.unwrap();

        let names: Vec<&str> = actors
            .iter()
            .map(|a| a.metadata.as_ref().unwrap().name.as_str())
            .collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(
            pages.seen,
            [
                ("ws".to_string(), LIST_PAGE_SIZE, String::new()),
                ("ws".to_string(), LIST_PAGE_SIZE, "p2".to_string()),
                ("ws".to_string(), LIST_PAGE_SIZE, "p3".to_string()),
            ]
        );
    }
}
