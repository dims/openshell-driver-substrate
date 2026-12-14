// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The driver's configuration file: what an operator decides once for a
//! deployment, as typed values. A caller's sandbox spec changes none of it.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use openshell_core::sandbox_env::{DEFAULT_SANDBOX_GID, DEFAULT_SANDBOX_UID};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

use crate::limits::{self, Size};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where the driver keeps the name of each sandbox.
    /// This path and each other one in the file is absolute.
    pub state_dir: PathBuf,
    pub substrate: Substrate,
    pub control: Control,
    pub images: Images,
    pub size: Sizes,
    pub network: Network,
    pub tokens: Tokens,
    pub relay: Relay,
    #[serde(default)]
    pub workload: Workload,
}

/// The way of each sandbox to its supervisor, which is an instance in the
/// supervisor pool of the gateway. The agent of the sandbox relays the
/// connection to the front of the pool, and the front asks the driver about
/// each connection.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relay {
    /// The front as an actor reaches it. Its TLS passes through Substrate's
    /// egress.
    pub front_host: String,
    pub front_port: u16,
    /// The CA of the front. An agent verifies the front with it, and it
    /// signs the client certificate that the front shows to the driver.
    /// The file holds certificates only: each agent gets them.
    pub front_ca_file: PathBuf,
    /// The only name in the subjectAltName of that client certificate, a
    /// DNS name in lower case. It is no address: its last label does not
    /// have digits only. The driver takes a question from a
    /// certificate with this name only. The driver cannot check that the
    /// CA gives the name to the front only.
    pub front_client_name: String,
    /// The CA that signs the client certificate of each agent, and its key.
    /// The front verifies an agent with the certificate.
    pub client_ca_cert_file: PathBuf,
    pub client_ca_key_file: PathBuf,
    /// Where the driver answers the front, such as `0.0.0.0:8444`. The
    /// certificate is the one of the endpoint of the agents.
    pub api_listen: String,
}

/// The identity of the workload in each sandbox. The driver cannot read the
/// users of an image, so the operator names one for the deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Workload {
    /// Not 0: a workload does not run as root. Not 4294967295, which
    /// setresuid(2) reads as no change.
    pub uid: u32,
    pub gid: u32,
}

impl Default for Workload {
    /// OpenShell's default.
    fn default() -> Self {
        Self {
            uid: DEFAULT_SANDBOX_UID,
            gid: DEFAULT_SANDBOX_GID,
        }
    }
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
    /// The agent (`agent/`): an image volume of the container.
    pub agent: String,
    /// OpenShell's sandbox image, unchanged: an image volume of the sandbox
    /// container.
    pub sandbox: String,
    /// The image of a sandbox whose spec names none.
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
    /// Where the endpoint of the agents listens, such as `0.0.0.0:17790`.
    pub launch_listen: String,
    /// The endpoint as an actor reaches it. An agent resolves the name as
    /// it is written here: no search list applies.
    pub launch_host: String,
    pub launch_port: u16,
    /// The driver's secret key for its replies to the agents: 64
    /// hexadecimal digits, from `openssl rand -hex 32`. Each template has
    /// the public half, so a new key gives each new sandbox a new template.
    pub launch_key_file: PathBuf,
    /// The endpoint's certificate chain, the leaf first, and the key of the
    /// leaf, in PEM. The leaf names `launch_host`, and Substrate's egress
    /// trusts the CA that signs the chain.
    pub launch_tls_cert_file: PathBuf,
    pub launch_tls_key_file: PathBuf,
    /// The address of `host.openshell.internal`: the supervisor of a
    /// sandbox dials it for the name. Without it a sandbox does not have
    /// the name.
    pub host_gateway_ip: Option<Ipv4Addr>,
}

/// The actor JWT that Substrate's egress puts on each request of an agent.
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
    let (control, network, tokens) = (&config.control, &config.network, &config.tokens);
    let relay = &config.relay;
    let images = &config.images;
    for image in [&images.agent, &images.sandbox]
        .into_iter()
        .chain(&images.default)
    {
        if !image
            .split_once("@sha256:")
            .is_some_and(|(name, digest)| !name.is_empty() && !digest.is_empty())
        {
            return Err(format!("image {image:?} is not name@sha256:digest"));
        }
    }
    let (default, largest) = (config.size.default, config.size.largest);
    if default.cpu_millicores > largest.cpu_millicores
        || default.memory_bytes > largest.memory_bytes
    {
        return Err("size.default is above size.largest".to_string());
    }
    for (key, id) in [
        ("workload.uid", config.workload.uid),
        ("workload.gid", config.workload.gid),
    ] {
        if id == 0 {
            return Err(format!("{key} is 0: a workload does not run as root"));
        }
        if id == u32::MAX {
            return Err(format!("{key} is {id}: the kernel reads it as no change"));
        }
    }
    let selector = &config.substrate.worker_selector;
    if selector.is_empty() {
        return Err("substrate.worker_selector names no label".to_string());
    }
    if selector.iter().any(|(k, v)| k.is_empty() || v.is_empty()) {
        return Err("substrate.worker_selector has an empty label".to_string());
    }
    for (key, value) in [
        ("substrate.atespace", &config.substrate.atespace),
        ("control.endpoint", &control.endpoint),
        ("tokens.issuer", &tokens.issuer),
        ("tokens.audience", &tokens.audience),
        ("tokens.jwks_url", &tokens.jwks_url),
        ("relay.api_listen", &relay.api_listen),
    ] {
        if value.is_empty() {
            return Err(format!("{key} is empty"));
        }
    }
    // A host goes into an egress rule and into a URL as it is.
    for (key, host, port) in [
        (
            "network.launch_host",
            &network.launch_host,
            network.launch_port,
        ),
        ("relay.front_host", &relay.front_host, relay.front_port),
    ] {
        if host.is_empty() || host.contains(['/', ':']) {
            return Err(format!("{key} {host:?} is not a host name"));
        }
        if port == 0 {
            return Err(format!("the port of {key} {host:?} is 0"));
        }
    }
    // The driver compares the name with the one of a certificate byte for
    // byte.
    let name = &relay.front_client_name;
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    };
    if name.len() > 253 || !name.split('.').all(label) {
        return Err(format!(
            "relay.front_client_name {name:?} is not a DNS name in lower case"
        ));
    }
    // A tool that makes a certificate can write a name with digits only in
    // its last label as an address, and the driver compares a DNS name only.
    if name
        .rsplit('.')
        .next()
        .is_some_and(|last| last.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!(
            "relay.front_client_name {name:?} must have a non-digit in its last label"
        ));
    }
    if let Some(ip) = network
        .host_gateway_ip
        .filter(|ip| ip.octets()[0] == 0 || ip.is_loopback() || ip.is_link_local())
    {
        return Err(format!(
            "network.host_gateway_ip {ip}: a member of the supervisor pool dials this address, \
             and it is in network 0, a loopback address or a link-local address"
        ));
    }
    // A relative path would depend on where the driver was started.
    for (key, path) in [
        ("state_dir", Some(&config.state_dir)),
        ("control.tls_ca_file", control.tls_ca_file.as_ref()),
        (
            "control.client_cert_file",
            control.client_cert_file.as_ref(),
        ),
        ("control.client_key_file", control.client_key_file.as_ref()),
        (
            "control.bearer_token_file",
            control.bearer_token_file.as_ref(),
        ),
        ("network.launch_key_file", Some(&network.launch_key_file)),
        (
            "network.launch_tls_cert_file",
            Some(&network.launch_tls_cert_file),
        ),
        (
            "network.launch_tls_key_file",
            Some(&network.launch_tls_key_file),
        ),
        ("tokens.jwks_ca_file", Some(&tokens.jwks_ca_file)),
        ("relay.front_ca_file", Some(&relay.front_ca_file)),
        (
            "relay.client_ca_cert_file",
            Some(&relay.client_ca_cert_file),
        ),
        ("relay.client_ca_key_file", Some(&relay.client_ca_key_file)),
    ] {
        if path.is_some_and(|path| !Path::new(path).is_absolute()) {
            return Err(format!("{key} is not an absolute path"));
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
            ("AGENT_IMAGE", "registry.example/agent@sha256:a"),
            (
                "OPENSHELL_SANDBOX_IMAGE",
                "registry.example/sandbox@sha256:b",
            ),
            ("DEFAULT_IMAGE", "registry.example/default@sha256:d"),
            (
                "LAUNCH_HOST",
                "openshell-driver.ate-openshell-microvm.svc.cluster.local",
            ),
            ("LAUNCH_PORT", "17790"),
            ("LAUNCH_AUDIENCE", "openshell-driver-substrate"),
            ("LARGEST_MEMORY", "1Gi"),
            ("HOST_GATEWAY_IP", "172.18.0.1"),
            (
                "FRONT_HOST",
                "openshell-front.openshell-supervisor.svc.cluster.local",
            ),
            ("FRONT_PORT", "8443"),
            ("FRONT_CLIENT_NAME", "openshell-front-client.internal"),
            ("FRONT_API_PORT", "8444"),
            ("WORKLOAD_UID", "1000"),
            ("WORKLOAD_GID", "1001"),
        ] {
            text = text.replace(&format!("${{{var}}}"), value);
        }
        assert!(!text.contains("${"), "a variable is not rendered");
        text
    }

    pub(crate) fn example() -> Config {
        parse(&example_text()).unwrap()
    }

    /// The longest name of the front that the configuration takes: 253
    /// bytes, in labels of 63 bytes or less.
    pub(crate) fn longest_name() -> String {
        [63, 63, 63, 61].map(|length| "a".repeat(length)).join(".")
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
        assert_eq!(config.network.launch_port, 17790);
        assert_eq!(
            config.network.launch_tls_cert_file,
            Path::new("/etc/openshell-driver-tls/tls.crt")
        );
        assert_eq!(
            config.network.launch_tls_key_file,
            Path::new("/etc/openshell-driver-tls/tls.key")
        );
        assert_eq!(
            (config.relay.front_host.as_str(), config.relay.front_port),
            (
                "openshell-front.openshell-supervisor.svc.cluster.local",
                8443
            )
        );
        assert_eq!(
            config.relay.front_client_name,
            "openshell-front-client.internal"
        );
        let longest = longest_name();
        assert_eq!(longest.len(), 253);
        let named = example_text().replace("openshell-front-client.internal", &longest);
        assert_eq!(parse(&named).unwrap().relay.front_client_name, longest);
        // Digits only in a label that is not the last one.
        for name in ["1.example", "10.front.internal"] {
            let named = example_text().replace("openshell-front-client.internal", name);
            assert_eq!(parse(&named).unwrap().relay.front_client_name, name);
        }
        assert_eq!(config.relay.api_listen, "0.0.0.0:8444");
        assert_eq!(
            config.relay.client_ca_key_file,
            Path::new("/etc/openshell-relay-client-ca/tls.key")
        );
        let address = "host_gateway_ip = \"172.18.0.1\"\n";
        assert_eq!(
            config.network.host_gateway_ip,
            Some(Ipv4Addr::new(172, 18, 0, 1))
        );
        let config = parse(&example_text().replace(address, "")).unwrap();
        assert_eq!(config.network.host_gateway_ip, None);
        assert_eq!(config.control.client_cert_file, None);
        let workload = Workload {
            uid: 1000,
            gid: 1001,
        };
        assert_eq!(config.workload, workload);
        // A file that names no identity: OpenShell's default.
        let text = example_text();
        let (before, table) = text.split_once("[workload]").unwrap();
        assert!(
            table.ends_with("gid = 1001\n"),
            "the last table of the file"
        );
        let default = Workload {
            uid: 1000,
            gid: 1000,
        };
        assert_eq!(parse(before).unwrap().workload, default);
    }

    #[test]
    fn refuses_a_file_with_a_wrong_value() {
        let text = example_text();
        // One byte more than the longest label, and than the longest name.
        let long_label = format!("\"{}.", "a".repeat(64));
        let long_name = format!("\"{}a\"", longest_name());
        for (what, from, to, error) in [
            (
                "a key with a wrong name",
                "state_dir =",
                "state_dri =",
                "unknown field `state_dri`",
            ),
            (
                "a group with a wrong name",
                "[tokens]",
                "[tokenz]",
                "unknown field `tokenz`",
            ),
            (
                "an agent image with no digest",
                "agent@sha256:a",
                "agent:latest",
                "is not name@sha256:digest",
            ),
            (
                "a sandbox image with no digest",
                "sandbox@sha256:b",
                "sandbox:latest",
                "is not name@sha256:digest",
            ),
            (
                "a default image with no digest",
                "default@sha256:d",
                "default:latest",
                "is not name@sha256:digest",
            ),
            (
                "an image with no name",
                "registry.example/agent@sha256:a",
                "@sha256:a",
                "is not name@sha256:digest",
            ),
            (
                "a size that is no quantity",
                "largest = { cpu = \"2\", memory = \"1Gi\" }",
                "largest = { cpu = \"2\", memory = \"1Gib\" }",
                "memory",
            ),
            (
                "a default size above the largest",
                "default = { cpu = \"2\"",
                "default = { cpu = \"4\"",
                "size.default is above size.largest",
            ),
            (
                "a port that is no port",
                "front_port = 8443",
                "front_port = 70000",
                "front_port",
            ),
            (
                "a port of 0",
                "launch_port = 17790",
                "launch_port = 0",
                "the port of network.launch_host",
            ),
            (
                "a workload that runs as root",
                "uid = 1000",
                "uid = 0",
                "workload.uid is 0",
            ),
            (
                "a workload of the group of root",
                "gid = 1001",
                "gid = 0",
                "workload.gid is 0",
            ),
            (
                "a uid that the kernel reads as no change",
                "uid = 1000",
                "uid = 4294967295",
                "workload.uid is 4294967295",
            ),
            (
                "a workload with no gid",
                "gid = 1001",
                "",
                "missing field `gid`",
            ),
            (
                "an empty worker selector",
                "{ workload = \"openshell-microvm\" }",
                "{}",
                "names no label",
            ),
            (
                "a worker label with no value",
                "{ workload = \"openshell-microvm\" }",
                "{ workload = \"\" }",
                "has an empty label",
            ),
            (
                "an empty host",
                "openshell-driver.ate-openshell-microvm.svc.cluster.local",
                "",
                "network.launch_host \"\" is not a host name",
            ),
            (
                "a host with a scheme",
                "launch_host = \"",
                "launch_host = \"http://",
                "is not a host name",
            ),
            (
                "a host address that is no IPv4 address",
                "\"172.18.0.1\"",
                "\"fd00::1\"",
                "invalid IPv4 address syntax",
            ),
            (
                "a host address on loopback",
                "\"172.18.0.1\"",
                "\"127.0.0.1\"",
                "network.host_gateway_ip 127.0.0.1: a member of the supervisor pool dials",
            ),
            (
                "a link-local host address",
                "\"172.18.0.1\"",
                "\"169.254.1.1\"",
                "network.host_gateway_ip 169.254.1.1",
            ),
            (
                "a host address of network 0",
                "\"172.18.0.1\"",
                "\"0.0.0.1\"",
                "network.host_gateway_ip 0.0.0.1",
            ),
            (
                "an empty Control endpoint",
                "endpoint = \"api.ate-system.svc:443\"",
                "endpoint = \"\"",
                "control.endpoint is empty",
            ),
            (
                "an empty issuer",
                "issuer = \"https://idp.ate-system.svc\"",
                "issuer = \"\"",
                "tokens.issuer is empty",
            ),
            (
                "a relative state directory",
                "state_dir = \"/var",
                "state_dir = \"var",
                "state_dir is not an absolute path",
            ),
            (
                "a relative file",
                "bearer_token_file = \"/var",
                "bearer_token_file = \"var",
                "control.bearer_token_file is not an absolute path",
            ),
            (
                "a relative key file",
                "launch_key_file = \"/etc",
                "launch_key_file = \"etc",
                "network.launch_key_file is not an absolute path",
            ),
            (
                "an endpoint with no certificate",
                "launch_tls_cert_file = \"/etc/openshell-driver-tls/tls.crt\"\n",
                "",
                "missing field `launch_tls_cert_file`",
            ),
            (
                "a file with no front",
                "front_port = 8443\n",
                "",
                "missing field `front_port`",
            ),
            (
                "a front with a port",
                "front_host = \"",
                "front_host = \"front:1.",
                "relay.front_host",
            ),
            (
                "a front on port 0",
                "front_port = 8443",
                "front_port = 0",
                "the port of relay.front_host",
            ),
            (
                "a front with no name",
                "front_client_name = \"openshell-front-client.internal\"\n",
                "",
                "missing field `front_client_name`",
            ),
            (
                "an empty name of the front",
                "\"openshell-front-client.internal\"",
                "\"\"",
                "relay.front_client_name \"\" is not a DNS name in lower case",
            ),
            (
                "a name of the front with a wildcard",
                "\"openshell-front-client.",
                "\"*.",
                "relay.front_client_name \"*.internal\"",
            ),
            (
                "a name of the front in upper case",
                "\"openshell-front-client.",
                "\"Openshell-front-client.",
                "relay.front_client_name \"Openshell-front-client.internal\"",
            ),
            (
                "a name of the front with an underscore",
                "\"openshell-front-client.",
                "\"openshell_front-client.",
                "relay.front_client_name \"openshell_front-client.internal\"",
            ),
            (
                "a name of the front with an empty label",
                "-client.internal\"",
                "-client.internal.\"",
                "relay.front_client_name \"openshell-front-client.internal.\"",
            ),
            (
                "a name of the front with a label of 64 bytes",
                "\"openshell-front-client.",
                long_label.as_str(),
                "internal\" is not a DNS name in lower case",
            ),
            (
                "a name of the front of 254 bytes",
                "\"openshell-front-client.internal\"",
                long_name.as_str(),
                "a\" is not a DNS name in lower case",
            ),
            (
                "a name of the front with a hyphen at the start of a label",
                "\"openshell-front-client.",
                "\"-openshell-front-client.",
                "relay.front_client_name \"-openshell-front-client.internal\"",
            ),
            (
                "a name of the front with a hyphen at the end of a label",
                "-client.internal\"",
                "-client-.internal\"",
                "relay.front_client_name \"openshell-front-client-.internal\"",
            ),
            (
                "a name of the front that is the text of an address",
                "\"openshell-front-client.internal\"",
                "\"10.0.0.5\"",
                "relay.front_client_name \"10.0.0.5\" must have a non-digit in its last label",
            ),
            (
                "a name of the front with digits only in its last label",
                "-client.internal\"",
                "-client.internal.7\"",
                "relay.front_client_name \"openshell-front-client.internal.7\" must have a \
                 non-digit in its last label",
            ),
            (
                "a name of the front that is one label of digits",
                "\"openshell-front-client.internal\"",
                "\"17790\"",
                "relay.front_client_name \"17790\" must have a non-digit in its last label",
            ),
            (
                "no address for the front",
                "api_listen = \"0.0.0.0:8444\"",
                "api_listen = \"\"",
                "relay.api_listen is empty",
            ),
            (
                "a relative CA of the front",
                "front_ca_file = \"/etc",
                "front_ca_file = \"etc",
                "relay.front_ca_file is not an absolute path",
            ),
            (
                "a relative certificate of the CA of the agents",
                "client_ca_cert_file = \"/etc",
                "client_ca_cert_file = \"etc",
                "relay.client_ca_cert_file is not an absolute path",
            ),
            (
                "a relative key of the CA of the agents",
                "client_ca_key_file = \"/etc",
                "client_ca_key_file = \"etc",
                "relay.client_ca_key_file is not an absolute path",
            ),
            (
                "a relative key of the certificate",
                "launch_tls_key_file = \"/etc",
                "launch_tls_key_file = \"etc",
                "network.launch_tls_key_file is not an absolute path",
            ),
        ] {
            assert_eq!(text.matches(from).count(), 1, "{what}");
            let err = parse(&text.replace(from, to)).unwrap_err();
            assert!(err.contains(error), "{what}: {err}");
        }
    }

    /// A key that no struct has, in each table of the file. A wrong name for
    /// an optional key would otherwise read as the key's absence.
    #[test]
    fn refuses_an_unknown_key_in_each_table() {
        let text = example_text();
        for (from, to) in [
            ("state_dir =", "extra = 1\nstate_dir ="),
            ("[substrate]", "[substrate]\nextra = 1"),
            ("[control]", "[control]\nextra = 1"),
            ("[images]", "[images]\nextra = 1"),
            ("[size]", "[size]\nextra = 1"),
            ("default = { cpu", "default = { extra = 1, cpu"),
            ("[network]", "[network]\nextra = 1"),
            ("[tokens]", "[tokens]\nextra = 1"),
            ("[relay]", "[relay]\nextra = 1"),
            ("[workload]", "[workload]\nextra = 1"),
        ] {
            assert_eq!(text.matches(from).count(), 1, "{from}");
            let err = parse(&text.replace(from, to)).unwrap_err();
            assert!(err.contains("unknown field `extra`"), "{from}: {err}");
        }
    }
}
