// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The launch of one generation of a sandbox: a manifest for the agent of
//! each container, from the gateway's launch authentication and the spec.
//! The files are the ones that openshell-driver-docker writes, with the
//! boundary on the actor's address. No other module names OpenShell's
//! boundary types.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::PathBuf;

use openshell_core::SandboxSessionId;
use openshell_core::isolation_registration::BUILTIN_BACKEND_NAME;
use openshell_core::jwt::SandboxLaunchAuthentication;
use openshell_core::proto::compute::v1::DriverSandbox;
use openshell_core::sandbox_env::{self, MainProcessConfig};
use openshell_isolation_interface::contract::{ProvisioningEvidence, ResolvedWorkloadIdentity};
use openshell_sandbox_backend::boundary_protocol::{
    BoundaryConfig, BoundaryListener, GatewayVerificationKey, SandboxRuntimeDescriptor,
    SandboxTlsClientConfig, SandboxTlsMaterial, SandboxTlsServerConfig, SandboxTransport,
    generate_sandbox_tls_material,
};
use sha2::{Digest, Sha256};
use wire::{File, Listen, Manifest};

use crate::config::Workload;
use crate::layout::{
    ACTOR_UID_FILE, AGENT_DIR, CONTROL_ADDRESS, IDENTITY_DIR, RUNTIME_DIR, SANDBOX_BINARY,
    SANDBOX_DIR, SUPERVISOR_BINARY, SUPERVISOR_CA_DIR, SUPERVISOR_DIR,
};
use crate::shape::LISTEN_WAIT_SECS;

/// The gateway as a supervisor reaches it.
#[derive(Clone, Debug, Default)]
pub struct Gateway {
    pub endpoint: String,
    pub tls_ca_pem: Option<String>,
    pub tls_server_name: Option<String>,
    /// The address a supervisor dials for `host.openshell.internal`.
    pub host_gateway_ip: Option<IpAddr>,
}

/// What the two agents of an actor run for one generation: a part for each
/// container. A start of the sandbox is a boot of the actor, and each agent
/// of the boot takes its part.
#[derive(Clone, Debug)]
pub struct Launch {
    /// The gateway's generation and a mark of the key material. Two
    /// launches of one gateway generation have other keys, so a part of the
    /// first is no part of the second.
    pub generation: String,
    /// Without the workload's working directory: `supervisor_part` adds it.
    pub supervisor: Manifest,
    pub sandbox: Manifest,
}

impl Launch {
    /// The part of the supervisor container, for a workload that starts in
    /// `workdir`.
    pub fn supervisor_part(&self, workdir: &str) -> Manifest {
        let mut part = self.supervisor.clone();
        part.argv
            .extend(["--workdir".to_string(), workdir.to_string()]);
        part
    }
}

/// The workspace of a sandbox whose workload starts in `workdir`, by
/// OpenShell's rule for the working directory of an image. OpenShell lets
/// the workload write its workspace, so a directory of the driver in the
/// sandbox container is none, and no directory around one.
pub fn workspace_root(workdir: &str) -> Result<String, String> {
    let root = openshell_core::driver_mounts::resolve_oci_workspace_root(workdir)?;
    for own in [
        SANDBOX_DIR,
        RUNTIME_DIR,
        SUPERVISOR_CA_DIR,
        AGENT_DIR,
        IDENTITY_DIR,
    ] {
        openshell_core::driver_mounts::validate_workspace_control_path(&root, own)?;
    }
    Ok(root)
}

/// The actor UID as the identity volume writes it in the sandbox container.
/// The sandbox refuses a launch whose claim is another one.
const ACTOR_UID_CLAIM: &str = "substrate.actor_uid";

/// The launch of `sandbox` in the actor `actor_uid`, with new key material.
/// Its workload runs as `workload`.
pub fn launch(
    sandbox: &DriverSandbox,
    launch_authentication: &[u8],
    gateway: &Gateway,
    workload: Workload,
    actor_uid: &str,
) -> Result<Launch, String> {
    launch_with(
        sandbox,
        launch_authentication,
        gateway,
        workload,
        actor_uid,
        |session| generate_sandbox_tls_material(session).map_err(|e| e.to_string()),
    )
}

/// `tls` makes the key material of the session.
fn launch_with(
    sandbox: &DriverSandbox,
    launch_authentication: &[u8],
    gateway: &Gateway,
    workload: Workload,
    actor_uid: &str,
    tls: impl FnOnce(SandboxSessionId) -> Result<SandboxTlsMaterial, String>,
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
    let tls = tls(session_id)?;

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
        image,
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
            route: None,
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
        transport: SandboxTransport::RuntimeInitiatedTcp {
            authority: tls.server_name.clone(),
            listen_address: CONTROL_ADDRESS.into(),
        },
        tls: SandboxTlsClientConfig {
            server_name: tls.server_name.clone(),
            trust_anchor_pem: tls.trust_anchor_pem.clone(),
        },
        host_gateway_ip: gateway.host_gateway_ip,
        resource_claims,
        provisioning_evidence: evidence,
    };

    let private = |dir: &str, name: &str, data: String| File {
        path: format!("{dir}/{name}"),
        mode: 0o600,
        data,
    };
    let in_supervisor = |name: &str| format!("{SUPERVISOR_DIR}/{name}");
    let mut files = vec![
        private(
            SUPERVISOR_DIR,
            "runtime-descriptor.json",
            json(&descriptor)?,
        ),
        private(SUPERVISOR_DIR, "auth.json", json(supervisor)?),
    ];
    let log_level = match spec.map(|s| s.log_level.as_str()) {
        None | Some("") => "info",
        Some(level) => level,
    };
    let mut env: BTreeMap<String, String> = [
        (
            sandbox_env::ADMITTED_ISOLATION_BACKEND,
            BUILTIN_BACKEND_NAME,
        ),
        (sandbox_env::ENDPOINT, &gateway.endpoint),
        (sandbox_env::SANDBOX_ID, &sandbox.id),
        (sandbox_env::SANDBOX, &sandbox.name),
        (sandbox_env::LOG_LEVEL, log_level),
        (
            sandbox_env::NETWORK_RUNTIME_CAPABILITIES,
            sandbox_env::POLICY_DNS_TRANSPARENT_TCP_CAPABILITY,
        ),
        // The SSH relay behind `openshell sandbox exec`.
        (sandbox_env::SSH_SOCKET_PATH, &in_supervisor("ssh.sock")),
        // The CA of the supervisor's proxy. The default is a directory in
        // `/etc`, which the supervisor's user cannot make.
        (sandbox_env::PROXY_TLS_DIR, &in_supervisor("proxy-tls")),
        (
            sandbox_env::MAIN_PROCESS_SPEC,
            &MainProcessConfig::encode_driver_spec(spec).map_err(|e| e.to_string())?,
        ),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .collect();
    if let Some(ca) = &gateway.tls_ca_pem {
        files.push(private(SUPERVISOR_DIR, "gateway-ca.pem", ca.clone()));
        env.insert(
            sandbox_env::TLS_CA.to_string(),
            in_supervisor("gateway-ca.pem"),
        );
    }
    if let Some(name) = &gateway.tls_server_name {
        env.insert(
            sandbox_env::GATEWAY_TLS_SERVER_NAME.to_string(),
            name.clone(),
        );
    }
    let argv = |words: &[&str]| words.iter().map(|word| word.to_string()).collect();

    let mark: String = Sha256::digest(tls.certificate_chain_pem.as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let generation = format!("{generation}-{mark}");
    Ok(Launch {
        supervisor: Manifest {
            generation: generation.clone(),
            files,
            env,
            argv: argv(&[
                SUPERVISOR_BINARY,
                "--backend-descriptor-file",
                &in_supervisor("runtime-descriptor.json"),
                "--auth-bundle-file",
                &in_supervisor("auth.json"),
            ]),
            wait_listen: None,
            relay: None,
        },
        sandbox: Manifest {
            generation: generation.clone(),
            files: vec![
                private(SANDBOX_DIR, "bootstrap.json", json(&boundary)?),
                private(SANDBOX_DIR, "server.crt", tls.certificate_chain_pem),
                private(SANDBOX_DIR, "server.key", tls.private_key_pem),
            ],
            env: BTreeMap::new(),
            argv: argv(&[
                SANDBOX_BINARY,
                "--bootstrap",
                &format!("{SANDBOX_DIR}/bootstrap.json"),
                "--log-level",
                log_level,
            ]),
            // The sandbox dials the supervisor here when it starts.
            wait_listen: Some(Listen {
                address: CONTROL_ADDRESS,
                seconds: LISTEN_WAIT_SECS,
            }),
            relay: None,
        },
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

    /// Key material that names its session and is no key.
    fn tls(mark: &str) -> impl Fn(SandboxSessionId) -> Result<SandboxTlsMaterial, String> {
        move |session| {
            Ok(SandboxTlsMaterial {
                server_name: format!("sandbox.{session}.openshell.internal"),
                trust_anchor_pem: format!("trust anchor {mark}"),
                certificate_chain_pem: format!("certificate chain {mark}"),
                private_key_pem: format!("private key {mark}"),
            })
        }
    }

    fn sandbox() -> DriverSandbox {
        DriverSandbox {
            id: "s1".to_string(),
            name: "name-of-s1".to_string(),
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
            endpoint: "https://gateway.test:17670".to_string(),
            tls_ca_pem: Some("gateway ca".to_string()),
            tls_server_name: Some("gateway.test".to_string()),
            host_gateway_ip: Some("172.18.0.1".parse().unwrap()),
        }
    }

    fn planned(gateway: &Gateway, mark: &str) -> Launch {
        launch_with(
            &sandbox(),
            &launch_authentication("generation-1"),
            gateway,
            Workload::default(),
            "u1",
            tls(mark),
        )
        .unwrap()
    }

    /// A manifest as text. A file that holds JSON is shown with its keys in
    /// order, one on each line.
    fn text(manifest: &Manifest) -> String {
        let mut text = format!("generation: {}\n", manifest.generation);
        writeln!(text, "argv: {:?}", manifest.argv).unwrap();
        for (name, value) in &manifest.env {
            writeln!(text, "env: {name}={value}").unwrap();
        }
        writeln!(text, "wait_listen: {:?}", manifest.wait_listen).unwrap();
        writeln!(text, "relay: {:?}", manifest.relay).unwrap();
        for file in &manifest.files {
            writeln!(text, "file: {} {:o}", file.path, file.mode).unwrap();
            let data = match serde_json::from_str::<Value>(&file.data) {
                Ok(value) => serde_json::to_string_pretty(&value).unwrap(),
                Err(_) => file.data.clone(),
            };
            writeln!(text, "{data}").unwrap();
        }
        text
    }

    #[test]
    fn the_manifests_of_a_launch_are_the_golden_ones() {
        let launch = planned(&gateway(), "a");
        let actual = format!(
            "== supervisor\n{}\n== sandbox\n{}",
            text(&launch.supervisor_part("/app")),
            text(&launch.sandbox)
        );
        crate::shape::tests::golden("launch.txt", &actual);
    }

    #[test]
    fn the_log_level_of_the_spec_reaches_both_processes() {
        let mut sandbox = sandbox();
        sandbox.spec.as_mut().unwrap().log_level = "debug".to_string();
        let launch = launch_with(
            &sandbox,
            &launch_authentication("generation-1"),
            &gateway(),
            Workload::default(),
            "u1",
            tls("a"),
        )
        .unwrap();
        assert_eq!(launch.supervisor.env[sandbox_env::LOG_LEVEL], "debug");
        assert_eq!(launch.sandbox.argv[3..], ["--log-level", "debug"]);
    }

    #[test]
    fn the_workload_of_a_launch_runs_as_the_identity_of_the_configuration() {
        let workload = Workload {
            uid: 1234,
            gid: 1235,
        };
        let launch = launch_with(
            &sandbox(),
            &launch_authentication("generation-1"),
            &gateway(),
            workload,
            "u1",
            tls("a"),
        )
        .unwrap();
        // The supervisor's descriptor and the bootstrap of the sandbox.
        for file in [&launch.supervisor.files[0], &launch.sandbox.files[0]] {
            let json: Value = serde_json::from_str(&file.data).unwrap();
            let identity = &json["workload_identity"];
            assert_eq!(
                (&identity["uid"], &identity["gid"]),
                (&Value::from(1234), &Value::from(1235)),
                "{}",
                file.path
            );
        }
    }

    #[test]
    fn a_launch_names_its_generation_with_a_mark_of_its_keys() {
        let (first, again, other) = (
            planned(&gateway(), "a"),
            planned(&gateway(), "a"),
            planned(&gateway(), "b"),
        );
        assert!(first.generation.starts_with("generation-1-"));
        assert_eq!(first.generation, again.generation);
        assert_ne!(first.generation, other.generation);
        for manifest in [&first.supervisor, &first.sandbox] {
            assert_eq!(manifest.generation, first.generation);
        }
    }

    #[test]
    fn a_gateway_with_no_ca_gives_the_supervisor_no_ca_file() {
        let launch = planned(
            &Gateway {
                tls_ca_pem: None,
                ..gateway()
            },
            "a",
        );
        let files: Vec<&str> = launch
            .supervisor
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            files,
            [
                "/tmp/openshell-supervisor/runtime-descriptor.json",
                "/tmp/openshell-supervisor/auth.json"
            ]
        );
        assert!(!launch.supervisor.env.contains_key(sandbox_env::TLS_CA));
    }

    #[test]
    fn a_launch_needs_the_actor_uid_and_a_valid_authentication() {
        let plan = |authentication: &[u8], actor_uid: &str| {
            let workload = Workload::default();
            launch_with(
                &sandbox(),
                authentication,
                &gateway(),
                workload,
                actor_uid,
                tls("a"),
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
        // The directories of the driver, one in one and one around one.
        for own in [
            SANDBOX_DIR,
            RUNTIME_DIR,
            SUPERVISOR_CA_DIR,
            AGENT_DIR,
            IDENTITY_DIR,
            "/.openshell/channel/sandbox/keys",
            "/.openshell",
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
