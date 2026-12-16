// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The launch of one generation of a sandbox, from the gateway's launch
//! authentication and the spec: the manifest for the agent of the actor,
//! and the registration of the sandbox's instance in the supervisor pool.
//! The sandbox dials its supervisor through the relay of the agent, with
//! the route of the launch. No other module names OpenShell's boundary
//! types.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::PathBuf;

use openshell_core::SandboxSessionId;
use openshell_core::jwt::SandboxLaunchAuthentication;
use openshell_core::proto::compute::v1::DriverSandbox;
use openshell_core::sandbox_env::{self, MainProcessConfig};
use openshell_isolation_interface::contract::{ProvisioningEvidence, ResolvedWorkloadIdentity};
use openshell_sandbox_backend::boundary_protocol::{
    BoundaryConfig, BoundaryListener, GatewayVerificationKey, SandboxRuntimeDescriptor,
    SandboxTlsClientConfig, SandboxTlsMaterial, SandboxTlsServerConfig, SandboxTransport,
    generate_sandbox_tls_material,
};
use openshell_sandbox_backend::runtime_routed::new_route_handle;
use openshell_supervisor_control::{
    ProxyCaMaterial, RegistrationTraceContext, SandboxInstanceRegistration, SecretPem,
};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
use sha2::{Digest, Sha256};
use wire::{File, Manifest, Relay};

use crate::config::Workload;
use crate::layout::{
    ACTOR_UID_FILE, AGENT_DIR, CONTROL_ADDRESS, IDENTITY_DIR, OPENSHELL_DIR, SANDBOX_BINARY,
    SANDBOX_DIR, SUPERVISOR_CA_DIR,
};

/// What a launch takes from the gateway's side of the network.
#[derive(Clone, Debug, Default)]
pub struct Gateway {
    /// The address a supervisor dials for `host.openshell.internal`.
    pub host_gateway_ip: Option<IpAddr>,
}

/// What one start of a sandbox runs: a start is a boot of the actor, and
/// the agent of the boot takes the launch with its first question.
#[derive(Clone)]
pub struct Launch {
    /// The gateway's generation and a mark of the key material. Two
    /// launches of one gateway generation have other keys, so the manifest
    /// of the first is none of the second.
    pub generation: String,
    /// The route of the sandbox's instance in the supervisor pool. Each
    /// launch has a new one.
    pub route: String,
    pub sandbox_id: String,
    sandbox: Part,
    /// A secret of the supervisor. Without the working directory of the
    /// workload, which the agent names.
    registration: SandboxInstanceRegistration,
}

/// The gateway's generation in `generation`, the generation of a launch.
pub(crate) fn gateway_generation(generation: &str) -> Option<&str> {
    generation.rsplit_once('-').map(|(gateway, _)| gateway)
}

/// The manifest of the sandbox container but for its relay. The driver
/// signs the certificate of the relay for the key that the question of the
/// agent names.
#[derive(Clone)]
struct Part {
    generation: String,
    files: Vec<File>,
    env: BTreeMap<String, String>,
    argv: Vec<String>,
}

/// The registration holds the tokens of the supervisor.
impl std::fmt::Debug for Launch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Launch")
            .field("generation", &self.generation)
            .field("route", &self.route)
            .field("sandbox_id", &self.sandbox_id)
            .finish_non_exhaustive()
    }
}

impl Launch {
    /// The manifest of the actor's agent, which runs `relay` for the
    /// sandbox.
    pub fn manifest(&self, relay: Relay) -> Manifest {
        let Part {
            generation,
            files,
            env,
            argv,
        } = self.sandbox.clone();
        Manifest {
            generation,
            files,
            env,
            argv,
            relay,
        }
    }

    /// What the supervisor pool gets, for a workload that starts in
    /// `workdir`. It goes to the pool only.
    pub fn registration(&self, workdir: &str) -> SandboxInstanceRegistration {
        SandboxInstanceRegistration {
            workdir: Some(workdir.to_string()),
            ..self.registration.clone()
        }
    }
}

/// What is new in each launch: the route, the keys of the sandbox's TLS
/// and the CA of the supervisor's proxy.
struct Material {
    route: String,
    tls: SandboxTlsMaterial,
    proxy_ca: ProxyCaMaterial,
}

/// The CA that the supervisor's proxy answers the workload's TLS with, as
/// openshell-driver-kubernetes makes it.
fn proxy_ca() -> Result<ProxyCaMaterial, String> {
    let key = KeyPair::generate().map_err(|e| format!("the key of the proxy CA: {e}"))?;
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let name = &mut params.distinguished_name;
    name.push(DnType::CommonName, "OpenShell Sandbox CA");
    name.push(DnType::OrganizationName, "OpenShell");
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let certificate = params
        .self_signed(&key)
        .map_err(|e| format!("the proxy CA: {e}"))?;
    Ok(ProxyCaMaterial {
        certificate_pem: certificate.pem(),
        private_key_pem: SecretPem::new(key.serialize_pem()),
    })
}

/// The workspace of a sandbox whose workload starts in `workdir`, by
/// OpenShell's rule for the working directory of an image. OpenShell lets
/// the workload write its workspace, so a directory of the driver in the
/// sandbox container is none, and no directory around one. OpenShell
/// refuses `/dev` and each directory in it, so the directory of the
/// sandbox's files is not in the list.
pub fn workspace_root(workdir: &str) -> Result<String, String> {
    let root = openshell_core::driver_mounts::resolve_oci_workspace_root(workdir)?;
    for own in [OPENSHELL_DIR, SUPERVISOR_CA_DIR, AGENT_DIR, IDENTITY_DIR] {
        openshell_core::driver_mounts::validate_workspace_control_path(&root, own)?;
    }
    Ok(root)
}

/// The actor UID as the identity volume writes it in the sandbox container.
/// The sandbox refuses a launch whose claim is another one.
const ACTOR_UID_CLAIM: &str = "substrate.actor_uid";

/// The launch of `sandbox` in the actor `actor_uid`, with a new route and
/// new key material. Its workload runs as `workload`. The pool takes the
/// registration of the launch: a start fails here and not at its boot.
pub fn launch(
    sandbox: &DriverSandbox,
    launch_authentication: &[u8],
    gateway: &Gateway,
    workload: Workload,
    actor_uid: &str,
) -> Result<Launch, String> {
    let mut launch = launch_with(
        sandbox,
        launch_authentication,
        gateway,
        workload,
        actor_uid,
        |session| {
            Ok(Material {
                route: new_route_handle(),
                tls: generate_sandbox_tls_material(session).map_err(|e| e.to_string())?,
                proxy_ca: proxy_ca()?,
            })
        },
    )?;
    launch.registration.trace_context = RegistrationTraceContext::current();
    let registration = &launch.registration;
    registration
        .validate()
        .and_then(|()| registration.to_assignment())
        .map_err(|e| format!("the registration of the sandbox: {e}"))?;
    Ok(launch)
}

/// `material` makes what is new in the launch of the session.
fn launch_with(
    sandbox: &DriverSandbox,
    launch_authentication: &[u8],
    gateway: &Gateway,
    workload: Workload,
    actor_uid: &str,
    material: impl FnOnce(SandboxSessionId) -> Result<Material, String>,
) -> Result<Launch, String> {
    if actor_uid.is_empty() {
        return Err("the actor has no uid".to_string());
    }
    let auth: SandboxLaunchAuthentication = serde_json::from_slice(launch_authentication)
        .map_err(|e| format!("launch authentication: {e}"))?;
    auth.validate()
        .map_err(|e| format!("launch authentication: {e}"))?;
    let supervisor = &auth.supervisor;
    let generation = supervisor.runtime_generation.to_string();
    let session_id = supervisor.session_id;
    let Material {
        route,
        tls,
        proxy_ca,
    } = material(session_id)?;

    let spec = sandbox.spec.as_ref();
    let image = spec
        .and_then(|s| s.template.as_ref())
        .map(|t| t.image.clone())
        .unwrap_or_default();
    let workload_identity = ResolvedWorkloadIdentity::new(
        workload.uid,
        workload.gid,
        Vec::new(),
        "image".to_string(),
        image.clone(),
    )
    .map_err(|e| e.to_string())?;
    // The sandbox and the supervisor only compare their copies of this.
    let evidence = ProvisioningEvidence::from_enforcement_evidence(
        &generation,
        format!(
            "{{\"backend\":\"agent-substrate\",\"actor\":{:?}}}",
            sandbox.id
        )
        .as_bytes(),
    )
    .map_err(|e| e.to_string())?;
    let verification_keys = auth
        .verification_keys
        .iter()
        .map(|key| {
            Ok(GatewayVerificationKey {
                key_id: key.key_id.clone(),
                public_key_pem: String::from_utf8(key.public_key_pem.clone())
                    .map_err(|e| format!("verification key {}: {e}", key.key_id))?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    // Both sides carry the claim and compare them. The sandbox also reads
    // the file, so material from an earlier actor of the name is refused.
    let resource_claims = BTreeMap::from([(ACTOR_UID_CLAIM.to_string(), actor_uid.to_string())]);

    let boundary = BoundaryConfig {
        boundary_id: sandbox.id.clone(),
        generation: generation.clone(),
        session_id,
        session_rotation: supervisor.session_rotation,
        auth_epoch: supervisor.auth_epoch,
        gateway_id: auth.gateway_id.clone(),
        verification_keys,
        listener: BoundaryListener::RuntimeInitiatedTlsTcp {
            authority: tls.server_name.clone(),
            addresses: vec![CONTROL_ADDRESS.into()],
            tls: SandboxTlsServerConfig {
                certificate_chain_path: PathBuf::from(format!("{SANDBOX_DIR}/server.crt")),
                private_key_path: PathBuf::from(format!("{SANDBOX_DIR}/server.key")),
            },
            route: Some(route.clone()),
        },
        resource_claims: resource_claims.clone(),
        resource_claim_files: BTreeMap::from([(
            ACTOR_UID_CLAIM.to_string(),
            PathBuf::from(IDENTITY_DIR).join(ACTOR_UID_FILE),
        )]),
        workload_identity: workload_identity.clone(),
        provisioning_evidence: evidence.clone(),
        child_env: child_env(sandbox),
    };
    let descriptor = SandboxRuntimeDescriptor {
        boundary_id: sandbox.id.clone(),
        generation: generation.clone(),
        session_id,
        workload_identity,
        transport: SandboxTransport::RuntimeInitiatedRouted {
            authority: tls.server_name.clone(),
            route: route.clone(),
        },
        tls: SandboxTlsClientConfig {
            server_name: tls.server_name.clone(),
            trust_anchor_pem: tls.trust_anchor_pem.clone(),
        },
        host_gateway_ip: gateway.host_gateway_ip,
        resource_claims,
        provisioning_evidence: evidence,
    };

    let private = |name: &str, data: String| File {
        path: format!("{SANDBOX_DIR}/{name}"),
        mode: 0o600,
        data,
    };
    let log_level = match spec.map(|s| s.log_level.as_str()) {
        None | Some("") => "info",
        Some(level) => level,
    };
    let mark: String = Sha256::digest(tls.certificate_chain_pem.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let registration = SandboxInstanceRegistration {
        route: route.clone(),
        sandbox_id: sandbox.id.clone(),
        sandbox_name: sandbox.name.clone(),
        runtime_descriptor: descriptor,
        auth: supervisor.clone(),
        main_process_spec: MainProcessConfig::encode_driver_spec(spec)
            .map_err(|e| e.to_string())?,
        workdir: None,
        container_image: image,
        proxy_ca,
        trace_context: None,
    };
    let generation = format!("{generation}-{mark}");
    Ok(Launch {
        sandbox: Part {
            generation: generation.clone(),
            files: vec![
                private("bootstrap.json", json(&boundary)?),
                private("server.crt", tls.certificate_chain_pem),
                private("server.key", tls.private_key_pem),
            ],
            env: BTreeMap::new(),
            argv: [
                SANDBOX_BINARY,
                "--bootstrap",
                &format!("{SANDBOX_DIR}/bootstrap.json"),
                "--log-level",
                log_level,
            ]
            .map(str::to_string)
            .to_vec(),
        },
        registration,
        route,
        sandbox_id: sandbox.id.clone(),
        generation,
    })
}

fn json<T: serde::Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}

/// The workload's environment: the template's, then the spec's over it,
/// minus the names OpenShell reserves for itself.
fn child_env(sandbox: &DriverSandbox) -> HashMap<String, String> {
    let spec = sandbox.spec.as_ref();
    let mut env: HashMap<String, String> = spec
        .and_then(|s| s.template.as_ref())
        .map(|t| t.environment.clone())
        .unwrap_or_default();
    if let Some(spec) = spec {
        env.extend(spec.environment.clone());
    }
    for reserved in [
        sandbox_env::ENDPOINT,
        sandbox_env::GATEWAY_TLS_SERVER_NAME,
        sandbox_env::MAIN_PROCESS_SPEC,
        sandbox_env::NETWORK_RUNTIME_CAPABILITIES,
        sandbox_env::OCI_IMAGE_USER,
        sandbox_env::SANDBOX,
        sandbox_env::SANDBOX_GID,
        sandbox_env::SANDBOX_ID,
        sandbox_env::SANDBOX_TOKEN,
        sandbox_env::SANDBOX_TOKEN_FILE,
        sandbox_env::SANDBOX_UID,
        sandbox_env::SSH_SOCKET_PATH,
        sandbox_env::TLS_CA,
        sandbox_env::TLS_CERT,
        sandbox_env::TLS_KEY,
        sandbox_env::USER_ENVIRONMENT,
    ] {
        env.remove(reserved);
    }
    env
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fmt::Write as _;

    use openshell_core::jwt::{
        CredentialEpoch, SecretJwt, SessionRotation, SessionVerificationKey, SupervisorAuthBundle,
    };
    use openshell_core::proto::compute::v1::{DriverSandboxSpec, DriverSandboxTemplate};
    use serde_json::Value;

    use super::*;

    /// What the gateway sends with a create or a start, as
    /// openshell-driver-docker's tests build it.
    pub(crate) fn launch_authentication(generation: &str) -> Vec<u8> {
        serde_json::to_vec(&SandboxLaunchAuthentication {
            supervisor: SupervisorAuthBundle {
                session_id: "6d1f4a52-0c7e-4b53-9a51-3f2e8c9d0b17".parse().unwrap(),
                runtime_generation: openshell_core::sandbox_generation::SandboxGenerationId::parse(
                    generation,
                )
                .unwrap(),
                session_rotation: SessionRotation::new(1).unwrap(),
                auth_epoch: CredentialEpoch::new(1).unwrap(),
                gateway_token: SecretJwt::parse("gateway.token.value").unwrap(),
                gateway_expires_at: i64::MAX,
                sandbox_token: SecretJwt::parse("sandbox.token.value").unwrap(),
                sandbox_expires_at: i64::MAX,
                ssh_host_private_key: None,
                traces_otlp_headers: None,
                ocsf_otlp_headers: None,
                agent_otlp_headers: None,
                otlp_tls: Vec::new(),
                traces_otlp_tls: None,
                ocsf_otlp_tls: None,
                agent_otlp_tls: None,
            },
            gateway_id: "gateway-test".to_string(),
            verification_keys: vec![SessionVerificationKey {
                key_id: "test-key".to_string(),
                public_key_pem: b"public-key".to_vec(),
            }],
        })
        .unwrap()
    }

    /// Material that names its session and is no key.
    fn material(mark: &str) -> impl Fn(SandboxSessionId) -> Result<Material, String> {
        move |session| {
            Ok(Material {
                route: format!("rt-000000000000000{mark}"),
                tls: SandboxTlsMaterial {
                    server_name: format!("sandbox.{session}.openshell.internal"),
                    trust_anchor_pem: format!("trust anchor {mark}"),
                    certificate_chain_pem: format!("certificate chain {mark}"),
                    private_key_pem: format!("private key {mark}"),
                },
                proxy_ca: ProxyCaMaterial {
                    certificate_pem: format!("proxy ca {mark}"),
                    private_key_pem: SecretPem::new(format!("proxy key {mark}")),
                },
            })
        }
    }

    pub(crate) fn sandbox(id: &str) -> DriverSandbox {
        DriverSandbox {
            id: id.to_string(),
            name: format!("name-of-{id}"),
            spec: Some(DriverSandboxSpec {
                template: Some(DriverSandboxTemplate {
                    image: "img@sha256:abc".to_string(),
                    environment: [("FROM_TEMPLATE", "template"), ("OPENSHELL_SANDBOX", "x")]
                        .map(|(name, value)| (name.to_string(), value.to_string()))
                        .into(),
                    ..Default::default()
                }),
                environment: [("FROM_TEMPLATE", "spec")]
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn gateway() -> Gateway {
        Gateway {
            host_gateway_ip: Some("172.18.0.1".parse().unwrap()),
        }
    }

    /// A launch of the sandbox `id` in the actor `u1` for the gateway's
    /// generation, as a start plans it: a new route and new keys.
    pub(crate) fn launch_of(id: &str, generation: &str) -> Launch {
        let authentication = launch_authentication(generation);
        launch(
            &sandbox(id),
            &authentication,
            &gateway(),
            Workload::default(),
            "u1",
        )
        .unwrap()
    }

    fn planned(mark: &str) -> Launch {
        launch_with(
            &sandbox("s1"),
            &launch_authentication("generation-1"),
            &gateway(),
            Workload::default(),
            "u1",
            material(mark),
        )
        .unwrap()
    }

    pub(crate) fn relay() -> Relay {
        Relay {
            listen: CONTROL_ADDRESS,
            host: "front.test".to_string(),
            port: 8443,
            ca_pem: "the ca of the front".to_string(),
            cert_pem: "a client certificate".to_string(),
        }
    }

    fn pretty(json: &str) -> String {
        match serde_json::from_str::<Value>(json) {
            Ok(value) => serde_json::to_string_pretty(&value).unwrap(),
            Err(_) => json.to_string(),
        }
    }

    /// A manifest as text. A file that holds JSON is shown with its keys in
    /// order, one on each line.
    fn text(manifest: &Manifest) -> String {
        let mut text = format!("generation: {}\n", manifest.generation);
        writeln!(text, "argv: {:?}", manifest.argv).unwrap();
        for (name, value) in &manifest.env {
            writeln!(text, "env: {name}={value}").unwrap();
        }
        writeln!(text, "relay: {:?}", manifest.relay).unwrap();
        for file in &manifest.files {
            writeln!(text, "file: {} {:o}", file.path, file.mode).unwrap();
            writeln!(text, "{}", pretty(&file.data)).unwrap();
        }
        text
    }

    #[test]
    fn the_manifest_and_the_registration_of_a_launch_are_the_golden_ones() {
        let launch = planned("a");
        let actual = format!(
            "== sandbox\n{}\n== registration\n{}\n",
            text(&launch.manifest(relay())),
            pretty(&json(&launch.registration("/app")).unwrap())
        );
        crate::shape::tests::golden("launch.txt", &actual);
    }

    // The agent writes each file of a manifest, and removes it only after
    // its child. openshell-sandbox reads and removes the three files that
    // its bootstrap names before it starts a workload, and no other one.
    #[test]
    fn the_files_of_a_launch_are_the_three_that_openshell_sandbox_reads() {
        let manifest = planned("a").manifest(relay());
        let argument = manifest.argv.iter().position(|word| word == "--bootstrap");
        let bootstrap = &manifest.argv[argument.unwrap() + 1];
        let file = manifest.files.iter().find(|file| file.path == *bootstrap);
        let boundary: BoundaryConfig = serde_json::from_str(&file.unwrap().data).unwrap();
        let BoundaryListener::RuntimeInitiatedTlsTcp { tls, .. } = boundary.listener else {
            panic!("{:?}", boundary.listener);
        };
        let mut reads = [
            PathBuf::from(bootstrap),
            tls.certificate_chain_path,
            tls.private_key_path,
        ];
        reads.sort();
        let mut files: Vec<PathBuf> = manifest
            .files
            .iter()
            .map(|file| (&file.path).into())
            .collect();
        files.sort();
        assert_eq!(files, reads);
        for (file, next) in files.iter().zip(&files[1..]) {
            assert_ne!(file, next);
        }
        for file in &files {
            assert_eq!(file.parent(), Some(std::path::Path::new(SANDBOX_DIR)));
        }
    }

    #[test]
    fn the_sandbox_dials_the_relay_with_the_route_of_its_instance() {
        let launch = planned("a");
        assert_eq!(launch.route, "rt-000000000000000a");
        assert_eq!(launch.sandbox_id, "s1");
        let manifest = launch.manifest(relay());
        assert_eq!(manifest.relay, relay());
        let bootstrap: Value = serde_json::from_str(&manifest.files[0].data).unwrap();
        let listener = &bootstrap["listener"];
        assert_eq!(listener["kind"], "runtime-initiated-tls-tcp");
        assert_eq!(listener["route"], launch.route.as_str(), "{bootstrap}");
        assert_eq!(listener["addresses"][0], CONTROL_ADDRESS.to_string());

        let registration = launch.registration("/app");
        assert_eq!(registration.route, launch.route);
        assert_eq!(registration.workdir.as_deref(), Some("/app"));
        assert_eq!(
            registration.runtime_descriptor.transport,
            SandboxTransport::RuntimeInitiatedRouted {
                authority: registration.runtime_descriptor.tls.server_name.clone(),
                route: launch.route.clone(),
            }
        );
        // The supervisor has the key of its proxy's CA.
        assert_eq!(registration.proxy_ca.certificate_pem, "proxy ca a");
        assert_eq!(
            registration.proxy_ca.private_key_pem.expose_secret(),
            "proxy key a"
        );
        // Nothing of the registration is in the manifest of the actor.
        let manifest = serde_json::to_string(&manifest).unwrap();
        for secret in ["gateway.token.value", "sandbox.token.value", "proxy key a"] {
            assert!(!manifest.contains(secret), "{secret}");
            assert!(!format!("{launch:?}").contains(secret), "{secret}");
        }
    }

    #[test]
    fn each_launch_has_a_new_route_and_keys_and_a_registration_that_the_pool_takes() {
        let (first, second) = (
            launch_of("s1", "generation-1"),
            launch_of("s1", "generation-1"),
        );
        assert_ne!(first.route, second.route);
        assert_ne!(first.generation, second.generation);
        let proxy_ca = |launch: &Launch| launch.registration("/app").proxy_ca;
        assert_ne!(proxy_ca(&first), proxy_ca(&second));
        for launch in [&first, &second] {
            let registration = launch.registration("/app");
            registration.validate().unwrap();
            let material = registration.to_assignment().unwrap().launch_material;
            assert!(material.len() < openshell_supervisor_control::MAX_LAUNCH_MATERIAL_BYTES);
        }
    }

    #[test]
    fn the_log_level_of_the_spec_reaches_the_sandbox() {
        let mut sandbox = sandbox("s1");
        sandbox.spec.as_mut().unwrap().log_level = "debug".to_string();
        let launch = launch_with(
            &sandbox,
            &launch_authentication("generation-1"),
            &gateway(),
            Workload::default(),
            "u1",
            material("a"),
        )
        .unwrap();
        assert_eq!(launch.sandbox.argv[3..], ["--log-level", "debug"]);
    }

    #[test]
    fn the_workload_of_a_launch_runs_as_the_identity_of_the_configuration() {
        let workload = Workload {
            uid: 1234,
            gid: 1235,
        };
        let launch = launch_with(
            &sandbox("s1"),
            &launch_authentication("generation-1"),
            &gateway(),
            workload,
            "u1",
            material("a"),
        )
        .unwrap();
        // The supervisor's descriptor and the bootstrap of the sandbox.
        let descriptor = serde_json::to_value(&launch.registration.runtime_descriptor).unwrap();
        let bootstrap: Value = serde_json::from_str(&launch.sandbox.files[0].data).unwrap();
        for json in [descriptor, bootstrap] {
            let identity = &json["workload_identity"];
            assert_eq!(
                (&identity["uid"], &identity["gid"]),
                (&Value::from(1234), &Value::from(1235)),
                "{json}"
            );
        }
    }

    #[test]
    fn a_launch_names_its_generation_with_a_mark_of_its_keys() {
        let (first, again, other) = (planned("a"), planned("a"), planned("b"));
        assert!(first.generation.starts_with("generation-1-"));
        assert_eq!(first.generation, again.generation);
        assert_ne!(first.generation, other.generation);
        assert_eq!(first.sandbox.generation, first.generation);
        // The pool has the generation of the gateway.
        let descriptor = &first.registration.runtime_descriptor;
        assert_eq!(descriptor.generation, "generation-1");
    }

    #[test]
    fn a_launch_needs_the_actor_uid_and_a_valid_authentication() {
        let plan = |authentication: &[u8], actor_uid: &str| {
            let workload = Workload::default();
            launch_with(
                &sandbox("s1"),
                authentication,
                &gateway(),
                workload,
                actor_uid,
                material("a"),
            )
            .unwrap_err()
        };
        assert_eq!(
            plan(&launch_authentication("generation-1"), ""),
            "the actor has no uid"
        );
        assert!(plan(b"{}", "u1").starts_with("launch authentication: "));
        // It parses and is not valid: no key verifies the supervisor's tokens.
        let mut no_keys: Value =
            serde_json::from_slice(&launch_authentication("generation-1")).unwrap();
        no_keys["verification_keys"] = Value::Array(Vec::new());
        assert!(
            plan(&serde_json::to_vec(&no_keys).unwrap(), "u1")
                .starts_with("launch authentication: ")
        );
    }

    #[test]
    fn the_workspace_is_the_working_directory_that_openshell_takes() {
        assert_eq!(workspace_root("/app").unwrap(), "/app");
        assert_eq!(
            workspace_root(crate::layout::WORKDIR).unwrap(),
            crate::layout::WORKDIR
        );
        for refused in ["app", "/app/../etc", "/proc/1", "/dev", "/run", "/opt"] {
            assert!(workspace_root(refused).is_err(), "{refused}");
        }
        // The directories of the driver, and one in the one of the sandbox's
        // files.
        let in_sandbox_dir = format!("{SANDBOX_DIR}/keys");
        for own in [
            SANDBOX_DIR,
            &in_sandbox_dir,
            crate::layout::RUNTIME_DIR,
            SUPERVISOR_CA_DIR,
            AGENT_DIR,
            IDENTITY_DIR,
            // Each directory of OpenShell's own one.
            "/.openshell",
            "/.openshell/channel/sandbox/keys",
            "/.openshell/channel/other",
        ] {
            assert!(workspace_root(own).is_err(), "{own}");
        }
    }

    // openshell-sandbox makes its directory below the one of the layout.
    #[test]
    fn the_ca_directory_is_the_one_of_openshell() {
        assert_eq!(
            crate::layout::SUPERVISOR_CA_DIR,
            openshell_sandbox_backend::SUPERVISOR_CA_RUNTIME_ROOT
        );
    }
}
