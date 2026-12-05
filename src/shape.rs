// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The shape of a sandbox's actor: its `ActorTemplate`, the template's name
//! and the egress rules, from the configuration, the image and the size.
//!
//! A template is named by a hash of its own encoding, so each create with
//! the same inputs uses the golden snapshot again, and a change to what the
//! template contains gets a new one.
//!
//! Nothing that varies per sandbox goes into a template. A snapshot freezes
//! process memory, so an environment variable set here comes back identical
//! in every actor restored from it. The sandbox id, the gateway-minted
//! sandbox token and the request's environment are per sandbox and are left
//! out for that reason; the bundle carries the environment to the workload.

use prost::Message;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::limits::Size;
use crate::{ateapi, layout};

const NAME_PREFIX: &str = "oshl-";

const SANDBOX: &str = "sandbox";
const SUPERVISOR: &str = "supervisor";

const SOCKET_VOLUME: &str = "socket-dir";
const SUPERVISOR_CA_VOLUME: &str = "supervisor-ca";
const IDENTITY_VOLUME: &str = "identity";

/// True for the name of a template that this driver made.
pub fn is_ours(template_name: &str) -> bool {
    template_name.starts_with(NAME_PREFIX)
}

/// The template of a sandbox, with no metadata. The sandbox container runs
/// `image`. The supervisor keeps its own container: the sandbox's resolver
/// points at the sandbox's relay, and the supervisor's policy DNS needs the
/// actor's resolver for upstream lookups.
pub fn template(config: &Config, image: &str, size: Size) -> ateapi::ActorTemplate {
    let network = &config.network;
    let container = |name: &str, image: &str, probe_port, mounts: &[(&str, &str)]| {
        ateapi::Container {
            name: name.to_string(),
            image: image.to_string(),
            command: layout::LAUNCHER
                .into_iter()
                .chain([name])
                .map(str::to_string)
                .collect(),
            env: vec![ateapi::EnvVar {
                name: "LAUNCH_URL".to_string(),
                value: format!("http://{}:{}", network.launch_host, network.launch_port),
            }],
            wakeup_probe: Some(ateapi::WakeupProbe {
                http_get: Some(ateapi::HttpGetAction {
                    path: layout::PROBE_PATH.to_string(),
                    port: probe_port,
                }),
                timeout_seconds: 30,
            }),
            volume_mounts: mounts
                .iter()
                .map(|(volume, path)| ateapi::VolumeMount {
                    name: volume.to_string(),
                    mount_path: path.to_string(),
                })
                .collect(),
            // openshell-sandbox refuses to run with a capability in its
            // bounding set, and Substrate grants a few by default.
            security_context: Some(ateapi::SecurityContext {
                capabilities: Some(ateapi::Capabilities {
                    drop: vec!["ALL".to_string()],
                    ..Default::default()
                }),
            }),
            ..Default::default()
        }
    };
    let durable_dir = |name: &str| ateapi::Volume {
        name: name.to_string(),
        durable_dir: Some(ateapi::DurableDirVolumeSource {}),
        ..Default::default()
    };
    let identity = [
        (ateapi::ActorMetadataField::Name, layout::ACTOR_NAME_FILE),
        (ateapi::ActorMetadataField::Atespace, layout::ATESPACE_FILE),
        (ateapi::ActorMetadataField::Uid, layout::ACTOR_UID_FILE),
    ];
    ateapi::ActorTemplate {
        worker_selector: Some(ateapi::Selector {
            match_labels: config.substrate.worker_selector.clone(),
        }),
        containers: vec![
            container(
                SANDBOX,
                image,
                layout::SANDBOX_PROBE_PORT,
                &[
                    (SOCKET_VOLUME, layout::SOCKET_DIR),
                    (SUPERVISOR_CA_VOLUME, layout::SUPERVISOR_CA_DIR),
                    (IDENTITY_VOLUME, layout::IDENTITY_DIR),
                ],
            ),
            container(
                SUPERVISOR,
                &config.images.runtime,
                layout::SUPERVISOR_PROBE_PORT,
                &[
                    (SOCKET_VOLUME, layout::SOCKET_DIR),
                    (IDENTITY_VOLUME, layout::IDENTITY_DIR),
                ],
            ),
        ],
        volumes: vec![
            durable_dir(SOCKET_VOLUME),
            durable_dir(SUPERVISOR_CA_VOLUME),
            ateapi::Volume {
                name: IDENTITY_VOLUME.to_string(),
                system_info: Some(ateapi::SystemInfoVolumeSource {
                    data_sources: vec![ateapi::SystemInfoDataSource {
                        actor_metadata: Some(ateapi::ActorMetadataDataSource {
                            items: identity
                                .into_iter()
                                .map(|(field, path)| ateapi::ActorMetadataItem {
                                    field: field as i32,
                                    path: path.to_string(),
                                })
                                .collect(),
                        }),
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            },
        ],
        // Whole-memory snapshots, so a restored sandbox is the frozen
        // process and not a fresh boot.
        snapshot_config: Some(ateapi::SnapshotConfig {
            preferred_fidelity: ateapi::SnapshotFidelity::Memory as i32,
            ..Default::default()
        }),
        resources: Some(ateapi::ResourceRequirements {
            limits: Some(ateapi::Resources {
                cpu_millicores: size.cpu_millicores,
                memory_bytes: size.memory_bytes,
            }),
        }),
        ..Default::default()
    }
}

/// A DNS-1123-safe name for `template`: a hash of its encoding with the
/// metadata blanked. prost encodes a given struct the same way every time,
/// so the name is stable across toolchains.
pub fn name(template: &ateapi::ActorTemplate) -> String {
    let mut template = template.clone();
    template.metadata = None;
    let digest = Sha256::digest(template.encode_to_vec());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{NAME_PREFIX}{hex}")
}

/// The egress rules of every actor: the launch endpoint, with the actor's
/// JWT put on the request; the gateway, whose TLS passes through; and the
/// hosts the operator lets the workloads reach.
pub fn egress_rules(config: &Config) -> Vec<ateapi::EgressRule> {
    let network = &config.network;
    let ports = |port: u16| {
        Some(ateapi::Ports {
            numbers: vec![i32::from(port)],
            ..Default::default()
        })
    };
    let http = |host: &str, port, effects| ateapi::EgressRule {
        http: Some(ateapi::HttpRule {
            hostnames: vec![host.to_string()],
            ports: ports(port),
            effects,
        }),
        ..Default::default()
    };
    let tls = |host: &str, port| ateapi::EgressRule {
        tls_passthrough: Some(ateapi::TlsPassthroughRule {
            hostnames: vec![host.to_string()],
            ports: ports(port),
        }),
        ..Default::default()
    };
    let actor_jwt = ateapi::HttpRuleEffects {
        replace_headers: vec![ateapi::CredentialHeader {
            header: "Authorization".to_string(),
            prefix: "Bearer ".to_string(),
            actor_jwt: Some(ateapi::ActorJwtSource {
                audiences: vec![config.tokens.audience.clone()],
                expiration_seconds: 600,
            }),
            ..Default::default()
        }],
    };
    let mut rules = vec![
        http(&network.launch_host, network.launch_port, Some(actor_jwt)),
        tls(&network.gateway_host, network.gateway_port),
    ];
    rules.extend(network.egress.iter().map(|e| {
        if e.tls {
            tls(&e.host, e.port)
        } else {
            http(&e.host, e.port, None)
        }
    }));
    rules
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use openshell_core::proto::compute::v1::{
        DriverSandbox, DriverSandboxSpec, DriverSandboxTemplate,
    };

    use super::*;
    use crate::config::tests::example;
    use crate::{SubstrateComputeConfig, fragment, template as fragments};

    const IMAGE: &str = "registry.example/sandbox@sha256:s";

    /// `actual` is the text of the file `name` in `src/golden`. With
    /// `UPDATE_GOLDEN` set, the test writes the file first.
    fn golden(name: &str, actual: &str) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/golden")
            .join(name);
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(&path, actual).unwrap();
        }
        let expected = std::fs::read_to_string(&path).unwrap();
        assert_eq!(actual, expected, "{}", path.display());
    }

    /// A harness file as `gateway-up.sh` renders it for `example()`.
    fn rendered(file: &str) -> String {
        let config = example();
        let network = &config.network;
        let mut text = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("harness/gateway")
                .join(file),
        )
        .unwrap();
        for (var, value) in [
            ("RUNTIME_IMAGE", config.images.runtime.clone()),
            ("ATESPACE", config.substrate.atespace.clone()),
            ("LAUNCH_HOST", network.launch_host.clone()),
            ("LAUNCH_PORT", network.launch_port.to_string()),
            ("LAUNCH_AUDIENCE", config.tokens.audience.clone()),
            ("GATEWAY_HOST", network.gateway_host.clone()),
            ("GATEWAY_PORT", network.gateway_port.to_string()),
            ("MODEL_HOST", network.egress[0].host.clone()),
            ("MODEL_PORT", network.egress[0].port.to_string()),
        ] {
            text = text.replace(&format!("${{{var}}}"), &value);
        }
        assert!(!text.contains("${"), "{file}: a variable is not rendered");
        text
    }

    #[test]
    fn the_template_is_the_one_of_the_harness_fragment() {
        let config = example();
        let built = template(&config, IMAGE, config.size.default);

        let fragment: ateapi::ActorTemplate = fragment::from_yaml(
            "substrate.ateapi.v1.ActorTemplate",
            &rendered("template.yaml.tmpl"),
        )
        .unwrap();
        let with_fragment = SubstrateComputeConfig {
            template_fragment: fragments::Fragment::new(fragment).unwrap(),
            ..Default::default()
        };
        let sandbox = DriverSandbox {
            spec: Some(DriverSandboxSpec {
                template: Some(DriverSandboxTemplate {
                    image: IMAGE.to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut synthesized = fragments::synthesize("", "", &sandbox, &with_fragment).unwrap();
        synthesized.metadata = None;
        assert_eq!(built, synthesized);
        assert_eq!(
            name(&built),
            fragments::name_for(&sandbox, &with_fragment).unwrap()
        );

        golden("template.txt", &format!("{built:#?}\n"));
    }

    #[test]
    fn the_egress_rules_are_the_ones_of_the_harness_file() {
        let rules = egress_rules(&example());
        let policy: ateapi::EgressPolicy = fragment::from_yaml(
            "substrate.ateapi.v1.EgressPolicy",
            &rendered("egress-policy.yaml.tmpl"),
        )
        .unwrap();
        assert_eq!(rules, policy.rules);

        golden("egress-rules.txt", &format!("{rules:#?}\n"));
    }

    // Pinned: a change to what a template contains renames every template
    // and orphans its golden snapshot, so it must be a deliberate change.
    #[test]
    fn name_is_stable_and_dns_safe_and_covers_each_input() {
        let config = example();
        let base = name(&template(&config, IMAGE, config.size.default));
        assert_eq!(base, "oshl-7dd10dba90e4a23d");
        assert!(is_ours(&base));
        assert!(
            base.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        );

        let other_image = template(
            &config,
            "registry.example/other@sha256:o",
            config.size.default,
        );
        assert_ne!(base, name(&other_image));
        let other_size = Size {
            cpu_millicores: 500,
            ..config.size.default
        };
        assert_ne!(base, name(&template(&config, IMAGE, other_size)));
        let mut other_pool = config.clone();
        other_pool
            .substrate
            .worker_selector
            .insert("workload".to_string(), "other".to_string());
        assert_ne!(
            base,
            name(&template(&other_pool, IMAGE, config.size.default))
        );
    }

    #[test]
    fn an_egress_host_with_tls_passes_through() {
        let mut config = example();
        config.network.egress[0].tls = true;
        let rules = egress_rules(&config);
        assert_eq!(rules.len(), 3);
        let rule = rules[2].tls_passthrough.as_ref().unwrap();
        assert_eq!(rule.hostnames, [config.network.egress[0].host.clone()]);
        assert_eq!(rule.ports.as_ref().unwrap().numbers, [11434]);
        assert!(rules[2].http.is_none());
    }
}
