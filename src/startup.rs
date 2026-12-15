// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The start of the driver from its configuration file. A gateway that
//! links the driver calls it.

use std::collections::HashSet;
use std::future::{Future, IntoFuture};
use std::path::Path;
use std::sync::Arc;

use openshell_supervisor_control::SharedSupervision;
use tokio_rustls::rustls::pki_types::CertificateDer;
use tokio_rustls::rustls::pki_types::pem::PemObject;

use crate::launches::{Control, Front, Launches};
use crate::substrate::{self, ActorReader, ActorWriter};
use crate::{
    ApiControl, Notices, SubstrateComputeDriver, config, endpoint, frontapi, jwt, leaf, plan,
    registry, shape, tickets,
};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// The prefix of a template of the driver mode with a supervisor in each actor.
const SUPERVISOR_IN_ACTOR: &str = "oshl-";

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// The certificates of `text` in DER. `text` is the content of
/// `relay.front_ca_file`: CERTIFICATE blocks and white space only, with one
/// block or more. An error is the fault, with no byte of `text`: such a file
/// can hold a key.
fn certificates(text: &str) -> Result<Vec<CertificateDer<'static>>, &'static str> {
    let base64 = |line: &str| {
        line.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    };
    let mut in_block = false;
    for line in text.lines().map(str::trim_end) {
        match (in_block, line) {
            (false, "-----BEGIN CERTIFICATE-----") => in_block = true,
            (true, "-----END CERTIFICATE-----") => in_block = false,
            (false, "") => {}
            (true, line) if base64(line) => {}
            (false, line) if line.starts_with("-----BEGIN ") => {
                return Err("a block that is no CERTIFICATE block");
            }
            (false, _) => return Err("text outside a CERTIFICATE block"),
            (true, _) => return Err("a CERTIFICATE block with a line that is not base64"),
        }
    }
    if in_block {
        return Err("a CERTIFICATE block with no end");
    }
    // The text of a PEM error can have a byte of `text`.
    let certificates = CertificateDer::pem_slice_iter(text.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "a CERTIFICATE block that does not decode")?;
    if certificates.is_empty() {
        return Err("no certificate");
    }
    Ok(certificates)
}

/// The two listeners of the driver, each one bound and with its TLS.
struct Listeners {
    /// The endpoint of the agents. A client shows no certificate.
    endpoint: endpoint::Listener,
    /// The answers to the front of the supervisor pool. A client shows the
    /// certificate of the front: one of the CA of `relay.front_ca_file`
    /// whose only name is `relay.front_client_name`.
    api: endpoint::Listener,
    /// The certificates of `relay.front_ca_file` in PEM, from the one read
    /// of the file: the roots of `api`, and the text for the agents. It
    /// holds no other text of the file.
    front_ca: String,
}

/// The listeners that `config` names. Both have the certificate of the
/// endpoint of the agents: the front verifies the driver with it.
async fn listeners(config: &config::Config) -> Result<Listeners, Error> {
    let (network, relay) = (&config.network, &config.relay);
    let (certificate, certificate_key) =
        (&network.launch_tls_cert_file, &network.launch_tls_key_file);
    let (chain, chain_key) = (read(certificate)?, read(certificate_key)?);
    let of_files = |e: String| {
        format!(
            "{}, {}: {e}",
            certificate.display(),
            certificate_key.display()
        )
    };
    let endpoint_tls = endpoint::tls(chain.as_bytes(), chain_key.as_bytes(), &network.launch_host)
        .map_err(of_files)?;
    let front_ca = certificates(&read(&relay.front_ca_file)?).map_err(|fault| {
        format!(
            "{}: the file must hold certificates only, and it has {fault}",
            relay.front_ca_file.display()
        )
    })?;
    // The text for the agents: each certificate in PEM again.
    let lines = pem::EncodeConfig::new().set_line_ending(pem::LineEnding::LF);
    let front_ca: String = front_ca
        .iter()
        .map(|certificate| {
            pem::encode_config(&pem::Pem::new("CERTIFICATE", &certificate[..]), lines)
        })
        .collect();
    let api_tls = frontapi::tls(
        chain.as_bytes(),
        chain_key.as_bytes(),
        &network.launch_host,
        front_ca.as_bytes(),
        &relay.front_client_name,
    )
    .map_err(|e| format!("{}: {}", relay.front_ca_file.display(), of_files(e)))?;
    // Both binds come first: a bind that fails then frees the other port at
    // once. The port of a `Listener` is free only after its task ends.
    let bind = async |listen: &str| {
        let bound = tokio::net::TcpListener::bind(listen).await;
        bound.map_err(|e| format!("{listen}: {e}"))
    };
    let (endpoint, api) = (
        bind(&network.launch_listen).await?,
        bind(&relay.api_listen).await?,
    );
    let endpoint = endpoint::Listener::new(endpoint, endpoint_tls)?;
    tracing::info!(listen = %network.launch_listen, "serving the endpoint of the agents");
    let api = endpoint::Listener::new(api, api_tls)?;
    tracing::info!(listen = %relay.api_listen, "serving the front of the supervisor pool");
    Ok(Listeners {
        endpoint,
        api,
        front_ca,
    })
}

/// The names of the actors of this driver in `atespace`, from one list of
/// the whole atespace. An atespace has one driver mode: an error for one
/// with actors of the other mode, which this driver does not run. A list
/// that failed is an error too: a driver that starts with no list can serve
/// beside such actors, and its sweep drops their records.
pub(crate) async fn live_actors(
    control: &dyn ActorReader,
    atespace: &str,
) -> Result<HashSet<String>, String> {
    let actors = substrate::list_atespace_actors(control, atespace)
        .await
        .map_err(|status| format!("atespace {atespace}: ListActors failed: {status}"))?;
    let (mut live, mut other) = (HashSet::new(), Vec::new());
    for actor in actors {
        let template = actor.actor_template.map(|t| t.name).unwrap_or_default();
        let name = actor.metadata.map(|m| m.name).unwrap_or_default();
        if template.starts_with(SUPERVISOR_IN_ACTOR) {
            other.push(name);
        } else if shape::is_ours(&template) {
            live.insert(name);
        }
    }
    if other.is_empty() {
        return Ok(live);
    }
    // The error names three of them at most.
    let (count, named) = (other.len(), other.len().min(3));
    let more = match count - named {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    // With another atespace and the same state_dir, the sweep of the start
    // drops the records of the other mode.
    Err(format!(
        "atespace {atespace} has actors of the driver mode with a supervisor in each actor: \
         {count} ({}{more}); delete them, or give this driver another atespace and another \
         state_dir",
        other[..named].join(", ")
    ))
}

/// The driver and the server of its two listeners: the endpoint of the
/// agents, and the answers to the front of the supervisor pool. The start
/// lists the atespace first (`live_actors`), and fails with no list. The
/// listeners are bound and the state directory is checked against that
/// list. The caller runs the server: a start needs it, and it ends
/// only on a failure. `supervision` is the supervisor pool of the gateway
/// that hosts the driver: each launch puts an instance into it.
pub async fn start(
    config_file: &Path,
    supervision: SharedSupervision,
) -> Result<
    (
        SubstrateComputeDriver,
        impl Future<Output = std::io::Result<()>> + Send + use<>,
    ),
    Error,
> {
    let config = config::parse(&read(config_file)?)
        .map_err(|e| format!("{}: {e}", config_file.display()))?;
    let control = Arc::new(ApiControl::new(&config.control)?);
    start_with(config, control, supervision).await
}

/// `start` with the configuration `config`, and with `control` for the
/// calls to Substrate.
async fn start_with(
    config: config::Config,
    control: Arc<dyn ActorWriter>,
    supervision: SharedSupervision,
) -> Result<
    (
        SubstrateComputeDriver,
        impl Future<Output = std::io::Result<()>> + Send + use<>,
    ),
    Error,
> {
    // The first step: a start that fails here read no record and bound no
    // port.
    let live = live_actors(&*control, &config.substrate.atespace).await?;
    let network = &config.network;
    let gateway = plan::Gateway {
        host_gateway_ip: network.host_gateway_ip.map(Into::into),
    };
    let registry = Arc::new(registry::Registry::open(
        config.state_dir.join("sandboxes"),
    )?);
    let tickets = Arc::new(tickets::Tickets::default());
    let notices = Notices::default();
    let key: wire::SecretKey = read(&network.launch_key_file)?
        .trim()
        .parse()
        .map_err(|e| format!("{}: {e}", network.launch_key_file.display()))?;
    let verifier = jwt::ActorJwtVerifier::new(
        config.tokens.issuer.clone(),
        config.tokens.audience.clone(),
        config.tokens.jwks_url.clone(),
        read(&config.tokens.jwks_ca_file)?.as_bytes(),
    )?;
    let relay = &config.relay;
    let issuer = leaf::Issuer::new(
        &read(&relay.client_ca_cert_file)?,
        &read(&relay.client_ca_key_file)?,
    )
    .map_err(|e| {
        format!(
            "{}, {}: {e}",
            relay.client_ca_cert_file.display(),
            relay.client_ca_key_file.display()
        )
    })?;
    // A start needs a certificate of this CA. A stop, a delete and the
    // recovery need none, so the driver starts with a CA that signs nothing.
    if let Err(err) = issuer.check() {
        tracing::warn!(%err, "no sandbox starts: the CA of the agents signs no certificate");
    }
    // The last step that can fail: a start that fails keeps no listener.
    let listeners = listeners(&config).await?;
    let launches = Launches::new(
        supervision,
        registry.clone(),
        tickets.clone(),
        notices.clone(),
        issuer,
        Front {
            host: relay.front_host.clone(),
            port: relay.front_port,
            ca_pem: listeners.front_ca,
        },
        Control {
            client: control.clone(),
            atespace: config.substrate.atespace.clone(),
        },
    );
    let endpoint = Arc::new(endpoint::Endpoint {
        atespace: config.substrate.atespace.clone(),
        verifier,
        registry: registry.clone(),
        tickets: tickets.clone(),
        launches: launches.clone(),
        notices: notices.clone(),
        key: key.clone(),
    });

    let driver = SubstrateComputeDriver::new(config, gateway, key, control, launches.clone());
    driver.recover(&live);
    let endpoint_server = axum::serve(listeners.endpoint, endpoint::router(endpoint)).into_future();
    let api_server = axum::serve(listeners.api, frontapi::router(launches)).into_future();
    let servers = async move {
        tokio::select! {
            result = endpoint_server => result,
            result = api_server => result,
        }
    };
    Ok((driver, servers))
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::path::PathBuf;
    use std::time::Duration;

    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use rcgen::{CustomExtension, DnType, SanType};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::timeout;
    use tokio_rustls::rustls::crypto::aws_lc_rs;
    use tokio_rustls::rustls::pki_types::{PrivateKeyDer, ServerName};
    use tokio_rustls::rustls::sign::{CertifiedKey, SingleCertAndKey};
    use tokio_rustls::rustls::{
        self, AlertDescription, ClientConfig, HandshakeKind, RootCertStore,
    };

    use super::*;
    use crate::ateapi::{self, ActorState};
    use crate::fake::FakeControl;
    use crate::frontapi::tests::{FRONT, agent_of, for_client, front_of, identity, signed};
    use crate::leaf::tests::ca;

    // A linked gateway builds its driver in a future that must be Send.
    #[test]
    fn start_is_send() {
        fn send<T: Send>(_: T) {}
        let supervision = openshell_supervisor_control::SharedSupervision::new();
        send(super::start(std::path::Path::new(""), supervision));
    }

    /// The files of a deployment and the configuration that names them.
    struct Deployment {
        config: config::Config,
        /// The certificate of the endpoint, which names `driver.test`.
        certificate: String,
        front_ca: (String, String),
        agents_ca: (String, String),
        _dir: tempfile::TempDir,
    }

    /// A deployment whose two listeners take a free port each. The name of
    /// its front is `FRONT`. It has no Substrate: a call to it fails at the
    /// empty token, before it dials.
    fn deployment() -> Deployment {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let (front_ca, agents_ca) = (ca("front"), ca("agents"));
        let (certificate, key) = endpoint::tests::certificate("driver.test");
        let mut config = config::tests::example();
        config.state_dir = dir.path().join("state");
        let ate_ca = file("ate-ca.crt", &ca("ate").0);
        config.tokens.jwks_ca_file = ate_ca.clone();
        config.control.endpoint = "127.0.0.1:1".to_string();
        config.control.tls_ca_file = Some(ate_ca);
        config.control.bearer_token_file = Some(file("token", ""));
        let (network, relay) = (&mut config.network, &mut config.relay);
        network.launch_host = "driver.test".to_string();
        network.launch_listen = "127.0.0.1:0".to_string();
        network.launch_key_file = file("launch.key", &wire::SecretKey::generate().hex());
        network.launch_tls_cert_file = file("tls.crt", &certificate);
        network.launch_tls_key_file = file("tls.key", &key);
        relay.api_listen = "127.0.0.1:0".to_string();
        relay.front_ca_file = file("front-ca.crt", &front_ca.0);
        relay.front_client_name = FRONT.to_string();
        relay.client_ca_cert_file = file("agents-ca.crt", &agents_ca.0);
        relay.client_ca_key_file = file("agents-ca.key", &agents_ca.1);
        Deployment {
            config,
            certificate,
            front_ca,
            agents_ca,
            _dir: dir,
        }
    }

    /// The configuration file of `deployment`: the file of the harness with
    /// the values of `deployment.config` that `deployment()` sets.
    fn config_file(deployment: &Deployment) -> PathBuf {
        let config = &deployment.config;
        let (control, network, relay) = (&config.control, &config.network, &config.relay);
        let path = |path: &Path| path.display().to_string();
        let file = |file: &Option<PathBuf>| path(file.as_ref().unwrap());
        let mut text = config::tests::example_text();
        for (key, value) in [
            ("state_dir", path(&config.state_dir)),
            ("endpoint", control.endpoint.clone()),
            ("tls_ca_file", file(&control.tls_ca_file)),
            ("bearer_token_file", file(&control.bearer_token_file)),
            ("launch_listen", network.launch_listen.clone()),
            ("launch_host", network.launch_host.clone()),
            ("launch_key_file", path(&network.launch_key_file)),
            ("launch_tls_cert_file", path(&network.launch_tls_cert_file)),
            ("launch_tls_key_file", path(&network.launch_tls_key_file)),
            ("jwks_ca_file", path(&config.tokens.jwks_ca_file)),
            ("front_ca_file", path(&relay.front_ca_file)),
            ("front_client_name", relay.front_client_name.clone()),
            ("client_ca_cert_file", path(&relay.client_ca_cert_file)),
            ("client_ca_key_file", path(&relay.client_ca_key_file)),
            ("api_listen", relay.api_listen.clone()),
        ] {
            let start = format!("{key} = ");
            let mut lines = text.lines().filter(|line| line.starts_with(&start));
            let (Some(line), None) = (lines.next(), lines.next()) else {
                panic!("{key}: not one line of the file has it");
            };
            text = text.replace(line, &format!("{start}{value:?}"));
        }
        let file = deployment._dir.path().join("driver.toml");
        std::fs::write(&file, text).unwrap();
        file
    }

    /// `listener` serves one page. Its port.
    fn serve(listener: endpoint::Listener) -> u16 {
        let port = axum::serve::Listener::local_addr(&listener).unwrap().port();
        let app = Router::new().route("/", get(async || "an answer"));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    /// A client with `identity` for the listener of `port`, which has
    /// `certificate`.
    fn client(
        certificate: &str,
        port: u16,
        identity: Option<reqwest::Identity>,
    ) -> reqwest::Client {
        let root = reqwest::Certificate::from_pem(certificate.as_bytes()).unwrap();
        let mut client = reqwest::Client::builder()
            .use_rustls_tls()
            // A proxy of the environment gets no request.
            .no_proxy()
            .add_root_certificate(root)
            .resolve("driver.test", ([127, 0, 0, 1], port).into());
        if let Some(identity) = identity {
            client = client.identity(identity);
        }
        client.build().unwrap()
    }

    /// The status of the page of the listener of `port`, which has
    /// `certificate`, for a client with `identity`. An error when the client
    /// got no answer.
    async fn ask(
        certificate: &str,
        port: u16,
        identity: Option<reqwest::Identity>,
    ) -> Result<StatusCode, String> {
        let url = format!("https://driver.test:{port}/");
        let answer = client(certificate, port, identity).get(url).send().await;
        answer
            .map(|answer| answer.status())
            .map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn the_front_reaches_the_api_and_an_agent_reaches_the_endpoint_only() {
        let Deployment {
            config,
            certificate,
            front_ca,
            agents_ca,
            _dir,
        } = deployment();
        let listeners = listeners(&config).await.unwrap();
        // The relay of an agent verifies the front with this text.
        assert_eq!(listeners.front_ca, front_ca.0);
        let (endpoint, api) = (serve(listeners.endpoint), serve(listeners.api));
        let ask = async |port, identity| ask(&certificate, port, identity).await;

        // The front: the certificate of its CA whose only name is its name.
        let front = identity(&front_of(&front_ca));
        assert_eq!(ask(api, Some(front.clone())).await, Ok(StatusCode::OK));
        let of_front_ca = |params| Some(identity(&signed(&front_ca, params)));
        // A certificate whose subjectAltName is the bytes `names`.
        let with_names = |names: &[u8]| {
            let mut params = for_client(&[]);
            let names = CustomExtension::from_oid_content(&[2, 5, 29, 17], names.to_vec());
            params.custom_extensions = vec![names];
            params
        };
        // The name of the front after `header`. `30 11 82 0f` is the header
        // of its DER, and the front can have it in a critical extension.
        let name_after = |header: &[u8]| with_names(&[header, FRONT.as_bytes()].concat());
        let mut critical = name_after(&[0x30, 0x11, 0x82, 0x0f]);
        critical.custom_extensions[0].set_criticality(true);
        assert_eq!(ask(api, of_front_ca(critical)).await, Ok(StatusCode::OK));

        // No TLS handshake of these clients ends. After the third one, each
        // has a certificate of the CA of the front.
        let (longer, start) = (format!("{FRONT}.example"), FRONT.replace(".test", ""));
        let mut uri = for_client(&[]);
        uri.subject_alt_names = vec![SanType::URI(FRONT.try_into().unwrap())];
        let mut subject = for_client(&[]);
        subject.distinguished_name.push(DnType::CommonName, FRONT);
        let refused = [
            (
                "an agent, with the certificate that the driver signed for it",
                Some(identity(&agent_of(&agents_ca))),
            ),
            ("no certificate", None),
            (
                "the name of the front from the CA of the agents",
                Some(identity(&front_of(&agents_ca))),
            ),
            (
                "a longer name that starts with the name",
                of_front_ca(for_client(&[&longer])),
            ),
            ("the start of the name", of_front_ca(for_client(&[&start]))),
            (
                "a wildcard that matches the name",
                of_front_ca(for_client(&[&FRONT.replace("front.", "*.")])),
            ),
            (
                "the name in upper case",
                of_front_ca(for_client(&[&FRONT.to_uppercase()])),
            ),
            (
                "the name and a second DNS name",
                of_front_ca(for_client(&[FRONT, "other.test"])),
            ),
            (
                "the name and an address",
                of_front_ca(for_client(&[FRONT, "127.0.0.1"])),
            ),
            ("the name as a URI", of_front_ca(uri)),
            (
                "a subjectAltName that is no list of names",
                of_front_ca(with_names(&[0x30, 1, 0xff])),
            ),
            (
                "the name as a constructed element",
                of_front_ca(name_after(&[0x30, 0x11, 0xa2, 0x0f])),
            ),
            (
                "the name with a length in the long form",
                of_front_ca(name_after(&[0x30, 0x12, 0x82, 0x81, 0x0f])),
            ),
            (
                "the name with a tag number in the long form",
                of_front_ca(name_after(&[0x30, 0x12, 0x9f, 0x02, 0x0f])),
            ),
            (
                "no subjectAltName, and the name as the subject",
                of_front_ca(subject),
            ),
        ];
        for (client, identity) in refused {
            let refused = ask(api, identity).await;
            assert!(refused.is_err(), "{client}: {refused:?}");
        }
        // The listener goes on after a client that it refused.
        assert_eq!(ask(api, Some(front)).await, Ok(StatusCode::OK));
        // An agent shows no certificate to the endpoint.
        assert_eq!(ask(endpoint, None).await, Ok(StatusCode::OK));
    }

    #[tokio::test]
    async fn an_agent_does_not_reach_the_api_when_one_ca_signs_for_the_front_too() {
        let Deployment {
            mut config,
            certificate,
            agents_ca: one_ca,
            _dir,
            ..
        } = deployment();
        // The CA of the agents is the CA of the front too.
        config.relay.front_ca_file = config.relay.client_ca_cert_file.clone();
        let api = serve(listeners(&config).await.unwrap().api);
        let ask =
            async |client: &(String, String)| ask(&certificate, api, Some(identity(client))).await;

        let (front, agent) = (front_of(&one_ca), agent_of(&one_ca));
        assert_eq!(ask(&front).await, Ok(StatusCode::OK));
        // A certificate is no secret: the agent can send the one of the
        // front behind its own.
        let with_front = (format!("{}{}", agent.0, front.0), agent.1.clone());
        for (client, identity) in [
            ("the agent", &agent),
            ("the agent, and the certificate of the front", &with_front),
        ] {
            let refused = ask(identity).await;
            assert!(refused.is_err(), "{client}: {refused:?}");
        }
    }

    #[tokio::test]
    async fn a_front_with_a_name_of_253_bytes_reaches_the_api() {
        let Deployment {
            mut config,
            certificate,
            front_ca,
            _dir,
            ..
        } = deployment();
        // The length of the subjectAltName of this name has two bytes.
        let name = config::tests::longest_name();
        config.relay.front_client_name = name.clone();
        let api = serve(listeners(&config).await.unwrap().api);
        let front = identity(&signed(&front_ca, for_client(&[&name])));
        assert_eq!(
            ask(&certificate, api, Some(front)).await,
            Ok(StatusCode::OK)
        );
    }

    #[tokio::test]
    async fn the_certificate_of_the_front_with_another_key_does_not_reach_the_api() {
        let Deployment {
            config,
            certificate,
            front_ca,
            _dir,
            ..
        } = deployment();
        let api = serve(listeners(&config).await.unwrap().api);
        let (front, key) = front_of(&front_ca);
        let (_, another_key) = front_of(&front_ca);
        // A client that shows the certificate of the front and signs its
        // handshake with `key`.
        let ask = async |key: &str| {
            let der = |pem: &str| CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
            let provider = Arc::new(aws_lc_rs::default_provider());
            let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap();
            let key = provider.key_provider.load_private_key(key).unwrap();
            let shown = SingleCertAndKey::from(CertifiedKey::new(vec![der(&front)], key));
            let mut roots = RootCertStore::empty();
            roots.add(der(&certificate)).unwrap();
            let tls = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_client_cert_resolver(Arc::new(shown));
            let client = reqwest::Client::builder()
                .use_preconfigured_tls(tls)
                .resolve("driver.test", ([127, 0, 0, 1], api).into());
            let url = format!("https://driver.test:{api}/");
            let answer = client.build().unwrap().get(url).send().await;
            answer
                .map(|answer| answer.status())
                .map_err(|e| e.to_string())
        };

        assert_eq!(ask(&key).await, Ok(StatusCode::OK));
        let refused = ask(&another_key).await;
        assert!(refused.is_err(), "{refused:?}");
    }

    #[tokio::test]
    async fn each_connection_of_the_front_to_the_api_is_a_full_handshake() {
        let Deployment {
            config,
            certificate,
            front_ca,
            _dir,
            ..
        } = deployment();
        let api = serve(listeners(&config).await.unwrap().api);
        let der = |pem: &str| CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
        let (front, key) = front_of(&front_ca);
        let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(der(&certificate)).unwrap();
        // One configuration for both connections. It keeps the sessions of
        // a server, and rustls offers a session only with the verifier and
        // the client certificate of the configuration that got it.
        let tls = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(vec![der(&front)], key)
            .unwrap();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
        // A step that does not end fails the test.
        let limit = Duration::from_secs(10);
        for connection in ["the first connection", "the second connection"] {
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", api));
            let tcp = timeout(limit, tcp).await.expect(connection).unwrap();
            let name = ServerName::try_from("driver.test").unwrap();
            let stream = timeout(limit, connector.connect(name, tcp)).await;
            let mut stream = stream.expect(connection).unwrap();
            let request = b"GET / HTTP/1.1\r\nHost: driver.test\r\nConnection: close\r\n\r\n";
            let written = timeout(limit, stream.write_all(request)).await;
            written.expect(connection).unwrap();
            // To the end of the connection: the client then read each
            // ticket that the server sent.
            let mut answer = String::new();
            let read = timeout(limit, stream.read_to_string(&mut answer)).await;
            read.expect(connection).unwrap();
            assert!(
                answer.starts_with("HTTP/1.1 200 OK\r\n"),
                "{connection}: {answer}"
            );
            let kind = stream.get_ref().1.handshake_kind();
            assert_eq!(kind, Some(HandshakeKind::Full), "{connection}");
        }
    }

    #[tokio::test]
    async fn the_start_refuses_a_file_of_the_ca_of_the_front_with_more_than_certificates() {
        let Deployment {
            config,
            front_ca: (certificate, key),
            _dir,
            ..
        } = deployment();
        let file = &config.relay.front_ca_file;
        let encrypted = key.replace("PRIVATE KEY", "ENCRYPTED PRIVATE KEY");
        let unknown = certificate.replace("CERTIFICATE", "TRUSTED CERTIFICATE");
        let no_end = certificate.replace("-----END CERTIFICATE-----\n", "");
        let other_block = "a block that is no CERTIFICATE block";
        for (what, text, fault) in [
            (
                "a key before the certificate",
                format!("{key}{certificate}"),
                other_block,
            ),
            (
                "a key after the certificate",
                format!("{certificate}{key}"),
                other_block,
            ),
            (
                "an encrypted key",
                format!("{encrypted}{certificate}"),
                other_block,
            ),
            (
                "a block with an unknown label",
                format!("{certificate}{unknown}"),
                other_block,
            ),
            (
                "text between two blocks",
                format!("{certificate}the next root\n{certificate}"),
                "text outside a CERTIFICATE block",
            ),
            (
                "a block in a block",
                format!("{no_end}{key}-----END CERTIFICATE-----\n"),
                "a CERTIFICATE block with a line that is not base64",
            ),
            (
                "a block with no end",
                no_end.clone(),
                "a CERTIFICATE block with no end",
            ),
            (
                "a block whose first line ends with a tab, after a certificate",
                format!(
                    "{certificate}{}",
                    certificate.replacen("-----\n", "-----\t\n", 1)
                ),
                "a CERTIFICATE block that does not decode",
            ),
            (
                "a block of one base64 digit",
                "-----BEGIN CERTIFICATE-----\nA\n-----END CERTIFICATE-----\n".to_string(),
                "a CERTIFICATE block that does not decode",
            ),
            ("an empty file", String::new(), "no certificate"),
            (
                "white space only",
                " \n\t\r\n".to_string(),
                "no certificate",
            ),
        ] {
            std::fs::write(file, text).unwrap();
            let err = listeners(&config).await.err().expect(what).to_string();
            // The name of the file and the fault: no byte of the file.
            let fault = format!("the file must hold certificates only, and it has {fault}");
            assert_eq!(err, format!("{}: {fault}", file.display()), "{what}");
        }
    }

    #[tokio::test]
    async fn the_agents_get_the_certificates_of_the_ca_of_the_front_and_no_other_text() {
        let Deployment {
            config,
            certificate,
            front_ca,
            _dir,
            ..
        } = deployment();
        // A rotation: the file has two roots. The lines of the first one
        // end with CR LF, and white space is around each block.
        let next_ca = ca("front");
        let file = format!(
            "\n{} \r\n\n{}\t\n",
            front_ca.0.replace('\n', "\r\n"),
            next_ca.0
        );
        std::fs::write(&config.relay.front_ca_file, file).unwrap();
        let listeners = listeners(&config).await.unwrap();
        // The two certificates, as rcgen writes them.
        let for_agents = &listeners.front_ca;
        assert_eq!(*for_agents, format!("{}{}", front_ca.0, next_ca.0));
        // An agent reads the roots of its relay with these calls.
        let mut roots = RootCertStore::empty();
        let mut read = Vec::new();
        for certificate in CertificateDer::pem_slice_iter(for_agents.as_bytes()) {
            read.push(certificate.unwrap());
            roots.add(read.last().unwrap().clone()).unwrap();
        }
        let der = |pem: &str| CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
        assert_eq!(read, [der(&front_ca.0), der(&next_ca.0)]);
        // The front of each root reaches the API.
        let api = serve(listeners.api);
        for ca in [&front_ca, &next_ca] {
            let front = Some(identity(&front_of(ca)));
            assert_eq!(ask(&certificate, api, front).await, Ok(StatusCode::OK));
        }
    }

    #[tokio::test]
    async fn a_start_serves_the_endpoint_and_the_api_on_the_ports_that_its_file_names() {
        let mut deployment = deployment();
        // A step that does not end fails the test.
        let limit = Duration::from_secs(10);
        let mut failed = 0;
        let (ports, _driver, server) = loop {
            // Two ports that differ: both sockets are open at one time.
            let held = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
            let ports = held.each_ref().map(|held| held.local_addr().unwrap());
            let [launch, api] = ports.map(|port| port.to_string());
            let config = &mut deployment.config;
            (config.network.launch_listen, config.relay.api_listen) = (launch.clone(), api.clone());
            let config = config::parse(&read(&config_file(&deployment)).unwrap()).unwrap();
            // Substrate has no actor.
            let substrate = Arc::new(FakeControl::default());
            // From here to the bind of the start, another test can take a
            // port. The start then fails at that port: the test starts again.
            drop(held);
            let started = start_with(config, substrate, SharedSupervision::new());
            let started = timeout(limit, started).await;
            match started.expect("the start ends") {
                Ok((driver, server)) => break (ports, driver, server),
                Err(err) => {
                    failed += 1;
                    let err = err.to_string();
                    let at_port = |port: &String| err.starts_with(&format!("{port}: "));
                    assert!(failed < 5 && [launch, api].iter().any(at_port), "{err}");
                }
            }
        };
        tokio::spawn(server);
        let [launch, api] = ports.map(|port| port.port());
        let certificate = &deployment.certificate;

        // The status of a POST to `path` of the listener of `port`.
        let post = async |port, identity, path: &str| {
            let url = format!("https://driver.test:{port}{path}");
            let request = client(certificate, port, identity).post(url);
            let answer = request.json(&json!({"routes": []})).send();
            let answer = timeout(limit, answer).await.expect(path);
            answer
                .map(|answer| answer.status())
                .map_err(|e| e.to_string())
        };
        // The endpoint of the agents is on the port of `launch_listen`: a
        // client shows no certificate.
        let no_bearer = post(launch, None, wire::PATH).await;
        assert_eq!(no_bearer, Ok(StatusCode::UNAUTHORIZED));
        for path in [frontapi::TERMS_PATH, frontapi::ADMIT_PATH] {
            let no_route = post(launch, None, path).await;
            assert_eq!(no_route, Ok(StatusCode::NOT_FOUND), "{path}");
        }
        // The answers to the front are on the port of `api_listen`.
        let front = Some(identity(&front_of(&deployment.front_ca)));
        let terms = post(api, front.clone(), frontapi::TERMS_PATH).await;
        assert_eq!(terms, Ok(StatusCode::OK));
        let no_route = post(api, front, wire::PATH).await;
        assert_eq!(no_route, Ok(StatusCode::NOT_FOUND));

        // A client with no certificate. TLS 1.3 ends its handshake before
        // the listener refuses it, so it sends the request and reads.
        let mut roots = RootCertStore::empty();
        let root = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
        roots.add(root).unwrap();
        let tls = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
        let refused = async {
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", api)).await;
            let name = ServerName::try_from("driver.test").unwrap();
            let stream = connector.connect(name, tcp.expect("a connection")).await;
            let mut stream = stream.expect("the handshake of the client");
            let request = format!(
                "POST {} HTTP/1.1\r\nHost: driver.test\r\nConnection: close\r\n\
                 Content-Type: application/json\r\nContent-Length: 13\r\n\r\n{{\"routes\":[]}}",
                frontapi::TERMS_PATH
            );
            let sent = stream.write_all(request.as_bytes()).await;
            sent.expect("the request");
            stream.flush().await.expect("the end of the request");
            stream.read(&mut [0u8; 1]).await
        };
        let refused = timeout(limit, refused).await;
        let refused = refused.expect("a client with no certificate");
        // A byte of an answer and the end of the stream are no refusal. The
        // alert names the refusal. A reset shows only that this client saw
        // no byte of an answer.
        let refused = refused.expect_err("a byte of an answer or the end of the stream");
        let alert = rustls::Error::AlertReceived(AlertDescription::CertificateRequired);
        let alert = refused.get_ref().and_then(|e| e.downcast_ref()) == Some(&alert);
        assert!(
            alert || refused.kind() == ErrorKind::ConnectionReset,
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_start_fails_at_a_file_of_the_control_before_it_binds_a_port() {
        let mut deployment = deployment();
        // The test has both ports for its whole run: a start that binds
        // before it reads the file fails at a port.
        let held = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let [launch, api] = held
            .each_ref()
            .map(|held| held.local_addr().unwrap().to_string());
        let missing = deployment._dir.path().join("no-such-file.crt");
        let config = &mut deployment.config;
        (config.network.launch_listen, config.relay.api_listen) = (launch, api);
        config.control.tls_ca_file = Some(missing.clone());

        let started = start(&config_file(&deployment), SharedSupervision::new()).await;
        let err = started.err().expect("a start with no CA of Substrate");
        assert!(
            err.to_string().contains(&missing.display().to_string()),
            "{err}"
        );
    }

    /// A template of the driver mode with a supervisor in each actor.
    const OTHER_MODE: &str = "oshl-0123456789abcdef";

    /// The record of the actor `old`, as the driver mode with a supervisor
    /// in each actor wrote it. Its file and its bytes.
    fn record_of_the_other_mode(config: &config::Config) -> (PathBuf, Vec<u8>) {
        let dir = config.state_dir.join("sandboxes");
        std::fs::create_dir_all(&dir).unwrap();
        let (file, bytes) = (dir.join("old.json"), br#"{"name":"n","workdir":"/w"}"#);
        std::fs::write(&file, bytes).unwrap();
        (file, bytes.to_vec())
    }

    /// The one call that a start that failed at its list sent.
    fn one_list(config: &config::Config) -> [String; 1] {
        [format!(
            "ListActors {} 1000 \"\"",
            config.substrate.atespace
        )]
    }

    #[tokio::test]
    async fn a_start_refuses_an_atespace_with_actors_of_the_other_mode() {
        let mut deployment = deployment();
        // The test has both ports for the start that the driver refuses: a
        // start that binds before its list fails at a port.
        let held = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let [launch, api] = held
            .each_ref()
            .map(|held| held.local_addr().unwrap().to_string());
        let config = &mut deployment.config;
        (config.network.launch_listen, config.relay.api_listen) = (launch, api);
        let (record, bytes) = record_of_the_other_mode(&deployment.config);
        let substrate = Arc::new(FakeControl::default());
        let others = ["old", "old-2", "old-3", "old-4"];
        for name in others {
            substrate.add_actor(name, OTHER_MODE, ActorState::Running);
        }
        substrate.add_actor("foreign", "another-template", ActorState::Running);
        let start_on = async |config: &config::Config| {
            start_with(config.clone(), substrate.clone(), SharedSupervision::new()).await
        };

        let refused = start_on(&deployment.config).await;
        let err = refused.err().expect("a start beside the other mode");
        assert_eq!(
            err.to_string(),
            "atespace ate-openshell-microvm has actors of the driver mode with a supervisor in \
             each actor: 4 (old, old-2, old-3 and 1 more); delete them, or give this driver \
             another atespace and another state_dir"
        );
        // The start sent the list only, and the record is as it was.
        assert_eq!(substrate.take_calls(), one_list(&deployment.config));
        assert_eq!(std::fs::read(&record).unwrap(), bytes);

        // The operator deleted the actors: the start goes on, and the
        // record of an actor that is gone goes as each one does.
        for name in others {
            let actor = Some(ateapi::ObjectRef {
                atespace: deployment.config.substrate.atespace.clone(),
                name: name.to_string(),
            });
            let request = ateapi::DeleteActorRequest {
                actor,
                options: None,
            };
            substrate.delete_actor(request).await.unwrap();
        }
        drop(held);
        let config = &mut deployment.config;
        config.network.launch_listen = "127.0.0.1:0".to_string();
        config.relay.api_listen = "127.0.0.1:0".to_string();
        let _started = start_on(&deployment.config).await.unwrap();
        assert!(!record.exists());
    }

    #[tokio::test]
    async fn a_start_whose_list_of_the_atespace_fails_changes_no_record() {
        let deployment = deployment();
        let (record, bytes) = record_of_the_other_mode(&deployment.config);
        let substrate = Arc::new(FakeControl::default());
        // A second list has the actor: no start gets to it.
        substrate.add_actor("old", OTHER_MODE, ActorState::Running);
        substrate.fail_next("ListActors", tonic::Status::unavailable("no connection"));

        let config = deployment.config.clone();
        let failed = start_with(config, substrate.clone(), SharedSupervision::new()).await;
        let err = failed.err().expect("a start with no list").to_string();
        let at_list = "atespace ate-openshell-microvm: ListActors failed: ";
        assert!(
            err.starts_with(at_list) && err.contains("no connection"),
            "{err}"
        );
        assert_eq!(substrate.take_calls(), one_list(&deployment.config));
        assert_eq!(std::fs::read(&record).unwrap(), bytes);
    }

    #[tokio::test]
    async fn a_start_with_no_answer_of_substrate_fails_before_it_opens_the_registry() {
        let deployment = deployment();
        let started = start(&config_file(&deployment), SharedSupervision::new()).await;
        let err = started.err().expect("a start with no Substrate");
        assert!(err.to_string().contains(": ListActors failed: "), "{err}");
        // `Registry::open` makes the directory.
        assert!(!deployment.config.state_dir.exists());
    }

    #[tokio::test]
    async fn a_start_with_no_port_for_the_api_keeps_no_port_of_the_endpoint() {
        let mut deployment = deployment();
        let config = &mut deployment.config;
        // Another listener has the port of the API.
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // The port of the endpoint is free: the listener that had it ends
        // with its statement.
        let free = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr();
        let free = free.unwrap().to_string();
        config.network.launch_listen = free.clone();
        config.relay.api_listen = taken.local_addr().unwrap().to_string();

        let err = listeners(config).await.err().unwrap().to_string();
        assert!(err.starts_with(&config.relay.api_listen), "{err}");
        // A later start takes the port of the endpoint.
        std::net::TcpListener::bind(&free).unwrap();
    }
}
