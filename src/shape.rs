// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The shape of a sandbox's actor: its `ActorTemplate`, the template's name
//! and the egress rules, from the configuration, the image and the size.
//!
//! A template is named by a hash of its own encoding, so each create with
//! the same inputs finds the template of the first one, and a change to
//! what the template contains gets a new one.
//!
//! Nothing of one sandbox goes into a template. The sandbox id and the
//! request's environment come to the agent with the launch of each start
//! (`plan`). The one secret of a template is the key of the container's
//! agent (`keys`), which opens the launch.
//!
//! The actor has one container, which runs the sandbox. Its supervisor is
//! an instance in the supervisor pool of the gateway (`launches`).

use openshell_core::proto::compute::v1::DriverSandbox;
use prost::Message;
use sha2::{Digest, Sha256};
use tonic::Status;
use wire::SecretKey;

use crate::config::Config;
use crate::limits::{self, Size};
use crate::{ateapi, keys, layout};

const NAME_PREFIX: &str = "oshs-";

const AGENT_VOLUME: &str = "agent";
const RUNTIME_VOLUME: &str = "runtime";
const IDENTITY_VOLUME: &str = "identity";

/// Substrate's name for the trust bundle of the CA that its egress answers
/// an `https` rule with.
const EGRESS_CA: &str = "egress-mitm.ate.dev";

/// Seconds that the agent of an actor has at a wakeup to get the launch of
/// the start and to run the sandbox.
const PROBE_TIMEOUT_SECS: i32 = 120;

/// What a sandbox asks of the shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub image: String,
    pub size: Size,
}

/// Why the driver does not run a sandbox.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    /// The spec is wrong.
    #[error("{0}")]
    Invalid(String),
    /// The spec asks for what this driver does not do.
    #[error("{0}")]
    Unsupported(String),
}

impl From<Refusal> for Status {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Invalid(text) => Status::invalid_argument(text),
            Refusal::Unsupported(text) => Status::failed_precondition(text),
        }
    }
}

/// The image and the size that `sandbox` asks for, or why the driver does
/// not run it. Validate and create both call it, so the gateway gets a
/// refusal before any platform state is touched.
pub fn request(sandbox: &DriverSandbox, config: &Config) -> Result<Request, Refusal> {
    let invalid = |text: &str| Refusal::Invalid(text.to_string());
    let unsupported = |text: &str| Refusal::Unsupported(text.to_string());
    let spec = sandbox
        .spec
        .as_ref()
        .ok_or_else(|| invalid("sandbox.spec is required"))?;
    let template = spec
        .template
        .as_ref()
        .ok_or_else(|| invalid("sandbox.spec.template is required"))?;
    if template.image.trim().is_empty() {
        return Err(invalid("sandbox.spec.template.image is required"));
    }
    // ate-api-server rejects an unpinned image at CreateActorTemplate; the
    // check here saves the round trip.
    if !template.image.contains("@sha256:") {
        return Err(invalid(
            "Substrate sandbox images must be pinned by digest (image@sha256:<digest>)",
        ));
    }
    if spec
        .resource_requirements
        .as_ref()
        .is_some_and(|r| r.gpu.is_some())
    {
        return Err(unsupported("the substrate driver does not allocate GPUs"));
    }
    if template.user_namespaces == Some(true) {
        return Err(unsupported(
            "the substrate driver does not run sandboxes in a user namespace",
        ));
    }
    if !template.agent_socket_path.trim().is_empty() {
        return Err(unsupported(
            "the substrate driver does not support template.agent_socket_path",
        ));
    }
    if template
        .platform_config
        .as_ref()
        .is_some_and(|config| !config.fields.is_empty())
    {
        return Err(unsupported(
            "the substrate driver does not support template.platform_config",
        ));
    }
    // Every launch names the uid and gid of the configuration, and the
    // sandbox runs the workload as them whatever the policy says. The
    // gateway takes workload_identity from the sandbox's own policy and then
    // puts the effective policy in the spec, so a global policy shows only
    // there.
    let identity = spec.workload_identity.as_ref();
    let process = spec.policy.as_ref().and_then(|p| p.process.as_ref());
    let (uid, gid) = (config.workload.uid, config.workload.gid);
    for (field, selector, id) in [
        ("run_as_user", identity.map_or("", |i| i.user.trim()), uid),
        ("run_as_group", identity.map_or("", |i| i.group.trim()), gid),
        (
            "run_as_user",
            process.map_or("", |p| p.run_as_user.trim()),
            uid,
        ),
        (
            "run_as_group",
            process.map_or("", |p| p.run_as_group.trim()),
            gid,
        ),
    ] {
        if selector.parse::<u32>().is_ok_and(|asked| asked != id) {
            return Err(Refusal::Unsupported(format!(
                "the substrate driver runs the workload as {uid}:{gid}; the policy's {field} is {selector}"
            )));
        }
    }
    // The limits are the size of the micro-VM. An actor template has no
    // field for a request.
    let resources = template.resources.as_ref();
    if resources.is_some_and(|r| !r.cpu_request.trim().is_empty()) {
        return Err(unsupported(
            "the substrate driver does not support resources.requests.cpu",
        ));
    }
    if resources.is_some_and(|r| !r.memory_request.trim().is_empty()) {
        return Err(unsupported(
            "the substrate driver does not support resources.requests.memory",
        ));
    }
    let size = limits::size(
        resources.map_or("", |r| r.cpu_limit.trim()),
        resources.map_or("", |r| r.memory_limit.trim()),
        config.size.default,
        config.size.largest,
    )
    .map_err(|e| Refusal::Invalid(format!("invalid sandbox spec: {e}")))?;
    Ok(Request {
        image: template.image.clone(),
        size,
    })
}

/// True for the name of a template that this driver made.
pub fn is_ours(template_name: &str) -> bool {
    template_name.starts_with(NAME_PREFIX)
}

/// The template of a sandbox, with no metadata. Its one container runs
/// `image`, unchanged. The first process is the agent, from an image
/// volume. `key` is the driver's key: the agent seals each request to it
/// with the key in its container's environment, and takes from it only a
/// reply for its container of the actor in the identity volume. The volume
/// also has the CA of Substrate's egress, which answers the agent's TLS.
pub fn template(
    config: &Config,
    key: &SecretKey,
    image: &str,
    size: Size,
) -> ateapi::ActorTemplate {
    let (network, images) = (&config.network, &config.images);
    let probe_port = layout::SANDBOX_PROBE_PORT;
    let container = |arguments: &[&str], mounts: &[(&str, &str)], capabilities: &[&str]| {
        let command = [
            layout::AGENT,
            "--endpoint",
            &format!("{}:{}", network.launch_host, network.launch_port),
            "--driver-key",
            &key.public().to_string(),
            "--actor-uid-file",
            &format!("{}/{}", layout::IDENTITY_DIR, layout::ACTOR_UID_FILE),
            "--egress-ca-file",
            &format!("{}/{}", layout::IDENTITY_DIR, layout::EGRESS_CA_FILE),
            "--dns",
            &layout::ACTOR_DNS.to_string(),
            "--probe-port",
            &probe_port.to_string(),
        ]
        .into_iter()
        .chain(arguments.iter().copied())
        .map(str::to_string)
        .collect();
        ateapi::Container {
            name: "sandbox".to_string(),
            image: image.to_string(),
            command,
            // Not an argument: each process of a container can read the
            // arguments of the first one.
            env: vec![ateapi::EnvVar {
                name: wire::KEY_ENV.to_string(),
                value: keys::agent(key).hex(),
            }],
            wakeup_probe: Some(ateapi::WakeupProbe {
                http_get: Some(ateapi::HttpGetAction {
                    path: layout::PROBE_PATH.to_string(),
                    port: i32::from(probe_port),
                }),
                timeout_seconds: PROBE_TIMEOUT_SECS,
            }),
            volume_mounts: mounts
                .iter()
                .map(|(volume, path)| ateapi::VolumeMount {
                    name: volume.to_string(),
                    mount_path: path.to_string(),
                })
                .collect(),
            // Substrate grants a few capabilities by default, and
            // openshell-sandbox refuses to run with one in its bounding
            // set. The container gets the ones of `capabilities` only. It
            // starts as root, whatever `USER` its image names: its agent
            // has a root phase.
            security_context: Some(ateapi::SecurityContext {
                capabilities: Some(ateapi::Capabilities {
                    add: capabilities.iter().map(|c| c.to_string()).collect(),
                    drop: vec!["ALL".to_string()],
                }),
                run_as_user: Some(0),
                run_as_group: Some(0),
                supplemental_groups: Vec::new(),
            }),
            ..Default::default()
        }
    };
    let image_volume = |name: &str, reference: &str| ateapi::Volume {
        name: name.to_string(),
        image: Some(ateapi::ImageVolumeSource {
            reference: reference.to_string(),
        }),
        ..Default::default()
    };
    ateapi::ActorTemplate {
        worker_selector: Some(ateapi::Selector {
            match_labels: config.substrate.worker_selector.clone(),
        }),
        containers: vec![container(
            // The agent starts as root, makes these for the workload,
            // and drops to the workload's identity for good. The
            // directories of an image can belong to another user, and
            // Substrate gives root no DAC_OVERRIDE by default.
            &[
                "--uid",
                &config.workload.uid.to_string(),
                "--gid",
                &config.workload.gid.to_string(),
                "--resolver-file",
                layout::RESOLVER_FILE,
                "--nameserver",
                layout::SANDBOX_DNS,
                "--private-dir",
                layout::SANDBOX_DIR,
                "--public-dir",
                layout::SUPERVISOR_CA_DIR,
                "--workdir",
                layout::WORKDIR,
            ],
            &[
                (AGENT_VOLUME, layout::AGENT_DIR),
                (RUNTIME_VOLUME, layout::RUNTIME_DIR),
                (IDENTITY_VOLUME, layout::IDENTITY_DIR),
            ],
            &["CHOWN", "DAC_OVERRIDE", "SETGID", "SETPCAP", "SETUID"],
        )],
        volumes: vec![
            image_volume(AGENT_VOLUME, &images.agent),
            image_volume(RUNTIME_VOLUME, &images.sandbox),
            ateapi::Volume {
                name: IDENTITY_VOLUME.to_string(),
                system_info: Some(ateapi::SystemInfoVolumeSource {
                    data_sources: vec![
                        ateapi::SystemInfoDataSource {
                            actor_metadata: Some(ateapi::ActorMetadataDataSource {
                                items: vec![ateapi::ActorMetadataItem {
                                    field: ateapi::ActorMetadataField::Uid as i32,
                                    path: layout::ACTOR_UID_FILE.to_string(),
                                }],
                            }),
                            ..Default::default()
                        },
                        ateapi::SystemInfoDataSource {
                            trust_bundle: Some(ateapi::TrustBundleDataSource {
                                names: vec![EGRESS_CA.to_string()],
                                path: layout::EGRESS_CA_FILE.to_string(),
                            }),
                            ..Default::default()
                        },
                    ],
                }),
                ..Default::default()
            },
        ],
        snapshot_config: Some(ateapi::SnapshotConfig {
            // The files and no memory: each resume is a boot, and the agent
            // of a boot has no launch but the one of the start that woke it.
            preferred_fidelity: ateapi::SnapshotFidelity::Rootfs as i32,
            // Each actor boots its own containers.
            golden_snapshot_config: Some(ateapi::GoldenSnapshotConfig {
                mode: ateapi::GoldenSnapshotMode::Disabled as i32,
            }),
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

/// Whether `rules` let a plain HTTP request reach the endpoint of the
/// agents, as the rules of a driver before TLS do. The egress puts the
/// actor's JWT on such a request and sends it in the clear.
pub fn plain_launch_rule(config: &Config, rules: &[ateapi::EgressRule]) -> bool {
    let network = &config.network;
    let port = i32::from(network.launch_port);
    rules
        .iter()
        .filter_map(|rule| rule.http.as_ref())
        .any(|http| {
            http.hostnames.contains(&network.launch_host)
                && http
                    .ports
                    .as_ref()
                    .is_some_and(|ports| ports.numbers.contains(&port))
        })
}

/// The egress rules of an actor: the endpoint of the agents, whose TLS the
/// egress ends to put the actor's JWT on the request and starts again to
/// the driver, and the front of the supervisor pool, whose TLS passes
/// through. The workload reaches each other host through its supervisor,
/// which is no part of the actor.
pub fn egress_rules(config: &Config) -> Vec<ateapi::EgressRule> {
    let (network, relay) = (&config.network, &config.relay);
    let ports = |port: u16| {
        Some(ateapi::Ports {
            numbers: vec![i32::from(port)],
            ..Default::default()
        })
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
    vec![
        ateapi::EgressRule {
            https: Some(ateapi::HttpsRule {
                hostnames: vec![network.launch_host.clone()],
                ports: ports(network.launch_port),
                effects: Some(actor_jwt),
                ..Default::default()
            }),
            ..Default::default()
        },
        ateapi::EgressRule {
            tls_passthrough: Some(ateapi::TlsPassthroughRule {
                hostnames: vec![relay.front_host.clone()],
                ports: ports(relay.front_port),
            }),
            ..Default::default()
        },
    ]
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;

    use openshell_core::proto::compute::v1::{
        DriverResourceRequirements, DriverSandboxSpec, DriverSandboxTemplate,
        GpuResourceRequirements, ResourceRequirements, WorkloadIdentityRequest,
    };
    use openshell_core::proto::sandbox::v1::{ProcessPolicy, SandboxPolicy};
    use tonic::Code;

    use super::*;
    use crate::config::tests::example;

    const IMAGE: &str = "registry.example/image@sha256:i";

    /// Alice's key of RFC 7748, section 6.1.
    pub(crate) fn key() -> SecretKey {
        "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a"
            .parse()
            .unwrap()
    }

    /// `actual` is the text of the file `name` in `src/golden`. With
    /// `UPDATE_GOLDEN=1`, the test writes the file first.
    pub(crate) fn golden(name: &str, actual: &str) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/golden")
            .join(name);
        if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
            std::fs::write(&path, actual).unwrap();
        }
        let expected = std::fs::read_to_string(&path).unwrap();
        assert_eq!(actual, expected, "{}", path.display());
    }

    fn sandbox(image: &str, edit: fn(&mut DriverSandboxSpec)) -> DriverSandbox {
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
    }

    #[test]
    fn the_template_and_the_egress_rules_are_the_golden_ones() {
        let config = example();
        let built = template(&config, &key(), IMAGE, config.size.default);
        golden("template.txt", &format!("{built:#?}\n"));
        golden(
            "egress-rules.txt",
            &format!("{:#?}\n", egress_rules(&config)),
        );
    }

    #[test]
    fn the_actor_has_one_container_and_its_command_is_the_agent() {
        let config = example();
        let built = template(&config, &key(), IMAGE, config.size.default);
        let [container] = built.containers.as_slice() else {
            panic!("{:?}", built.containers);
        };
        assert_eq!(
            (container.name.as_str(), container.image.as_str()),
            ("sandbox", IMAGE)
        );
        assert_eq!(container.command[..2], [layout::AGENT, "--endpoint"]);
        let images: Vec<&str> = built
            .volumes
            .iter()
            .filter_map(|volume| Some(volume.image.as_ref()?.reference.as_str()))
            .collect();
        assert_eq!(
            images,
            [config.images.agent.as_str(), config.images.sandbox.as_str()]
        );
    }

    /// `rule` as its kind, its ports and its hostnames.
    fn brief(rule: &ateapi::EgressRule) -> String {
        let (kind, names, ports) = match (&rule.http, &rule.https, &rule.tls_passthrough) {
            (Some(http), _, _) => ("http", &http.hostnames, &http.ports),
            (_, Some(https), _) => ("https", &https.hostnames, &https.ports),
            (_, _, Some(tls)) => ("tls", &tls.hostnames, &tls.ports),
            _ => panic!("{rule:?}"),
        };
        let numbers = &ports.as_ref().unwrap().numbers;
        format!("{kind} {numbers:?} {}", names.join(" "))
    }

    #[test]
    fn an_actor_reaches_the_endpoint_of_the_agents_and_the_front_only() {
        let config = example();
        let rules = egress_rules(&config);
        let briefs: Vec<String> = rules.iter().map(brief).collect();
        assert_eq!(
            briefs,
            [
                "https [17790] openshell-driver.ate-openshell-microvm.svc.cluster.local",
                "tls [8443] openshell-front.openshell-supervisor.svc.cluster.local",
            ]
        );
        // The token of the actor goes to the endpoint only.
        let effects = rules[0].https.as_ref().unwrap().effects.as_ref().unwrap();
        let [header] = effects.replace_headers.as_slice() else {
            panic!("{effects:?}");
        };
        assert_eq!(header.header, "Authorization");
        assert_eq!(
            header.actor_jwt.as_ref().unwrap().audiences,
            [config.tokens.audience.as_str()]
        );
        assert!(!plain_launch_rule(&config, &rules));
    }

    // Pinned: a change to what a template contains renames every template,
    // and a sandbox of the old one keeps the old one, so it must be a
    // deliberate change.
    #[test]
    fn name_is_stable_and_dns_safe_and_covers_each_input() {
        let config = example();
        let base = name(&template(&config, &key(), IMAGE, config.size.default));
        assert_eq!(base, "oshs-100559d3458249ac");
        assert!(is_ours(&base));
        // The name of the driver mode with a supervisor in each actor.
        assert!(!is_ours(&base.replace("oshs-", "oshl-")));
        assert!(
            base.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        );

        let other_image = template(
            &config,
            &key(),
            "registry.example/other@sha256:o",
            config.size.default,
        );
        assert_ne!(base, name(&other_image));
        let other_size = Size {
            cpu_millicores: 500,
            ..config.size.default
        };
        assert_ne!(base, name(&template(&config, &key(), IMAGE, other_size)));
        let other_key = SecretKey::generate();
        assert_ne!(
            base,
            name(&template(&config, &other_key, IMAGE, config.size.default))
        );
        let mut other_pool = config.clone();
        other_pool
            .substrate
            .worker_selector
            .insert("workload".to_string(), "other".to_string());
        assert_ne!(
            base,
            name(&template(&other_pool, &key(), IMAGE, config.size.default))
        );
        let mut other_identity = config.clone();
        other_identity.workload.uid = 1234;
        let other_identity = template(&other_identity, &key(), IMAGE, config.size.default);
        assert_ne!(base, name(&other_identity));
        let agent = &other_identity.containers[0].command;
        let uid = agent.iter().position(|word| word == "--uid").unwrap();
        assert_eq!(agent[uid + 1..uid + 4], ["1234", "--gid", "1001"]);
    }

    #[test]
    fn request_takes_the_limits_of_the_spec_and_the_default_size_for_the_rest() {
        let config = example();
        let sizes = &config.size;
        let with_limits = |cpu: &'static str, memory: &'static str| {
            let mut sb = sandbox(IMAGE, |_| {});
            sb.spec
                .as_mut()
                .unwrap()
                .template
                .as_mut()
                .unwrap()
                .resources = Some(DriverResourceRequirements {
                cpu_limit: cpu.to_string(),
                memory_limit: memory.to_string(),
                ..Default::default()
            });
            request(&sb, &config)
        };
        assert_eq!(
            request(&sandbox(IMAGE, |_| {}), &config).unwrap(),
            Request {
                image: IMAGE.to_string(),
                size: sizes.default,
            }
        );
        assert_eq!(
            with_limits("500m", "256Mi").unwrap().size,
            Size {
                cpu_millicores: 500,
                memory_bytes: 256 << 20,
            }
        );
        assert_eq!(
            with_limits("", "512Mi").unwrap().size,
            Size {
                memory_bytes: 512 << 20,
                ..sizes.default
            }
        );
        for (cpu, memory, what) in [
            ("two", "", "cpu_limit \"two\""),
            ("2001m", "", "cpu_limit \"2001m\" is above the largest size"),
            ("", "2Gi", "memory_limit \"2Gi\" is above the largest size"),
        ] {
            let status = Status::from(with_limits(cpu, memory).unwrap_err());
            assert_eq!(status.code(), Code::InvalidArgument, "{what}");
            assert!(status.message().contains(what), "{what}: {status}");
        }
        assert_eq!(with_limits("2", "1Gi").unwrap().size, sizes.largest);
    }

    #[test]
    fn request_refuses_what_the_driver_does_not_run() {
        let config = example();
        // The one name the gateway accepts, and the identity of every launch.
        for (user, group) in [("sandbox", "sandbox"), ("1000", "1001")] {
            let mut sb = sandbox("img@sha256:abc", |_| {});
            sb.spec.as_mut().unwrap().workload_identity = Some(WorkloadIdentityRequest {
                user: user.to_string(),
                group: group.to_string(),
            });
            assert!(request(&sb, &config).is_ok(), "{user}:{group}");
        }
        // The identity is the one of the configuration.
        let mut other = config.clone();
        other.workload.uid = 1234;
        let mut sb = sandbox("img@sha256:abc", |_| {});
        let identity = |user: &str| {
            Some(WorkloadIdentityRequest {
                user: user.to_string(),
                group: String::new(),
            })
        };
        sb.spec.as_mut().unwrap().workload_identity = identity("1234");
        assert!(request(&sb, &other).is_ok());
        sb.spec.as_mut().unwrap().workload_identity = identity("1000");
        assert_eq!(
            request(&sb, &other).unwrap_err().to_string(),
            "the substrate driver runs the workload as 1234:1001; the policy's run_as_user is 1000"
        );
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
                "run_as_user is 65532",
                sandbox("img@sha256:abc", |s| {
                    s.workload_identity = Some(WorkloadIdentityRequest {
                        user: "65532".to_string(),
                        group: "sandbox".to_string(),
                    })
                }),
            ),
            (
                Code::FailedPrecondition,
                "run_as_group is 65532",
                sandbox("img@sha256:abc", |s| {
                    s.workload_identity = Some(WorkloadIdentityRequest {
                        user: "1000".to_string(),
                        group: "65532".to_string(),
                    })
                }),
            ),
            // A global policy is in the spec's policy only.
            (
                Code::FailedPrecondition,
                "run_as_user is 65532",
                sandbox("img@sha256:abc", |s| {
                    s.policy = Some(SandboxPolicy {
                        process: Some(ProcessPolicy {
                            run_as_user: "65532".to_string(),
                            run_as_group: String::new(),
                        }),
                        ..Default::default()
                    })
                }),
            ),
            (
                Code::FailedPrecondition,
                "run_as_group is 65532",
                sandbox("img@sha256:abc", |s| {
                    s.policy = Some(SandboxPolicy {
                        process: Some(ProcessPolicy {
                            run_as_user: "sandbox".to_string(),
                            run_as_group: "65532".to_string(),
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
            let status = Status::from(request(&sb, &config).unwrap_err());
            assert_eq!(status.code(), code, "{what}: {status}");
            assert!(status.message().contains(what), "{what}: {status}");
        }
    }
}
