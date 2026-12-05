// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The driver's configuration file: what an operator decides once for a
//! deployment, as typed values. A caller's sandbox spec changes none of it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

use crate::limits::{self, Size};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where the driver keeps the name, the stop mark and the bundle of each
    /// sandbox.
    pub state_dir: PathBuf,
    pub substrate: Substrate,
    pub control: Control,
    pub images: Images,
    pub size: Sizes,
    pub network: Network,
    pub tokens: Tokens,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Substrate {
    /// The atespace of every actor and actor template. One serves every
    /// workspace: the gateway names the workspace at create only, so a get,
    /// a stop, a start or a delete could not find another one.
    pub atespace: String,
    /// Worker labels every template selects. The pool they name decides the
    /// sandbox class.
    pub worker_selector: BTreeMap<String, String>,
    /// Seconds to wait for the golden snapshot of a new template.
    #[serde(default = "template_ready_timeout_secs")]
    pub template_ready_timeout_secs: u64,
}

fn template_ready_timeout_secs() -> u64 {
    180
}

/// How to reach ate-api-server.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Control {
    /// `host:port`.
    pub endpoint: String,
    /// The CA bundle that verifies the server's certificate. Without it the
    /// driver dials plaintext.
    pub tls_ca_file: Option<PathBuf>,
    /// The name on the server's certificate, when it is not the endpoint's
    /// host.
    pub tls_server_name: Option<String>,
    /// An mTLS client certificate and its key, set together.
    pub client_cert_file: Option<PathBuf>,
    pub client_key_file: Option<PathBuf>,
    /// A bearer token file, such as a projected ServiceAccount token. The
    /// driver reads it for every call, so a rotated token needs no restart.
    pub bearer_token_file: Option<PathBuf>,
}

/// Images, each pinned by digest.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Images {
    /// The image of the supervisor container (`runtime/`).
    pub runtime: String,
    /// The image of a sandbox whose spec names none. It must meet
    /// runtime/README.md like any sandbox image.
    pub default: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sizes {
    /// The limits of a sandbox whose spec names none, as Kubernetes
    /// quantities: `{ cpu = "2", memory = "1Gi" }`.
    #[serde(deserialize_with = "size")]
    pub default: Size,
    /// The largest limits a spec may name.
    #[serde(deserialize_with = "size")]
    pub largest: Size,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// Where the launch endpoint listens, such as `0.0.0.0:17790`.
    pub launch_listen: String,
    /// The launch endpoint as an actor reaches it.
    pub launch_host: String,
    pub launch_port: u16,
    /// The gateway as a supervisor reaches it, over TLS.
    pub gateway_host: String,
    pub gateway_port: u16,
    /// The CA bundle a supervisor verifies the gateway with.
    pub gateway_ca_file: Option<PathBuf>,
    /// More hosts a workload may reach.
    #[serde(default)]
    pub egress: Vec<EgressHost>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EgressHost {
    pub host: String,
    pub port: u16,
    /// The host speaks TLS, which Substrate's egress passes through. The
    /// default is plain HTTP.
    #[serde(default)]
    pub tls: bool,
}

/// The actor JWT that Substrate's egress puts on each launch request.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tokens {
    pub issuer: String,
    pub audience: String,
    /// The issuer's JWKS URL, and the CA that signs its certificate.
    pub jwks_url: String,
    pub jwks_ca_file: PathBuf,
}

fn size<'de, D: Deserializer<'de>>(d: D) -> Result<Size, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Quantities {
        cpu: String,
        memory: String,
    }
    let q = Quantities::deserialize(d)?;
    Ok(Size {
        cpu_millicores: limits::cpu_millicores(&q.cpu)
            .map_err(|e| D::Error::custom(format!("cpu {e}")))?,
        memory_bytes: limits::memory_bytes(&q.memory)
            .map_err(|e| D::Error::custom(format!("memory {e}")))?,
    })
}

/// The configuration from the file's text, checked.
pub fn parse(text: &str) -> Result<Config, String> {
    let config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
    for image in std::iter::once(&config.images.runtime).chain(&config.images.default) {
        if !image.contains("@sha256:") {
            return Err(format!("image {image:?} is not pinned by digest"));
        }
    }
    let (default, largest) = (config.size.default, config.size.largest);
    if default.cpu_millicores > largest.cpu_millicores
        || default.memory_bytes > largest.memory_bytes
    {
        return Err("size.default is above size.largest".to_string());
    }
    if config.substrate.worker_selector.is_empty() {
        return Err("substrate.worker_selector names no label".to_string());
    }
    let network = &config.network;
    for (key, value) in [
        ("substrate.atespace", &config.substrate.atespace),
        ("network.launch_host", &network.launch_host),
        ("network.gateway_host", &network.gateway_host),
    ]
    .into_iter()
    .chain(
        network
            .egress
            .iter()
            .map(|e| ("network.egress.host", &e.host)),
    ) {
        if value.is_empty() {
            return Err(format!("{key} is empty"));
        }
    }
    Ok(config)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The harness's file, rendered as `gateway-up.sh` renders it.
    pub(crate) fn example_text() -> String {
        let mut text = include_str!("../harness/gateway/driver.toml.tmpl").to_string();
        for (var, value) in [
            ("ATESPACE", "ate-openshell-microvm"),
            ("RUNTIME_IMAGE", "registry.example/runtime@sha256:r"),
            ("DEFAULT_IMAGE", "registry.example/default@sha256:d"),
            (
                "LAUNCH_HOST",
                "openshell-driver.ate-openshell-microvm.svc.cluster.local",
            ),
            ("LAUNCH_PORT", "17790"),
            ("LAUNCH_AUDIENCE", "openshell-driver-substrate"),
            (
                "GATEWAY_HOST",
                "openshell-gateway.ate-openshell-microvm.svc.cluster.local",
            ),
            ("GATEWAY_PORT", "17670"),
            (
                "MODEL_HOST",
                "ollama.ate-openshell-microvm.svc.cluster.local",
            ),
            ("MODEL_PORT", "11434"),
        ] {
            text = text.replace(&format!("${{{var}}}"), value);
        }
        assert!(!text.contains("${"), "a variable is not rendered");
        text
    }

    pub(crate) fn example() -> Config {
        parse(&example_text()).unwrap()
    }

    #[test]
    fn parses_typed_values_and_fills_the_defaults() {
        let config = example();
        assert_eq!(
            config.size.default,
            Size {
                cpu_millicores: 2000,
                memory_bytes: 1 << 30,
            }
        );
        assert_eq!(config.substrate.template_ready_timeout_secs, 180);
        assert_eq!(config.network.launch_port, 17790);
        assert!(!config.network.egress[0].tls);
        assert_eq!(config.control.client_cert_file, None);
    }

    #[test]
    fn refuses_a_file_with_a_wrong_value() {
        let text = example_text();
        for (what, from, to) in [
            ("an unknown key", "state_dir =", "state_dri ="),
            ("a missing group", "[tokens]", "[tokenz]"),
            (
                "an image with no digest",
                "runtime@sha256:r",
                "runtime:latest",
            ),
            (
                "a default image with no digest",
                "default@sha256:d",
                "default:latest",
            ),
            (
                "a size that is no quantity",
                "memory = \"1Gi\" }",
                "memory = \"1Gib\" }",
            ),
            (
                "a default size above the largest",
                "default = { cpu = \"2\"",
                "default = { cpu = \"4\"",
            ),
            ("a port that is no port", "17670", "70000"),
            (
                "an empty worker selector",
                "{ workload = \"openshell-microvm\" }",
                "{}",
            ),
            (
                "an empty host",
                "openshell-driver.ate-openshell-microvm.svc.cluster.local",
                "",
            ),
        ] {
            assert!(text.contains(from), "{what}");
            assert!(parse(&text.replace(from, to)).is_err(), "{what}");
        }
    }
}
