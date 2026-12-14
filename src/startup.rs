// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The start of the driver from its configuration file. A gateway that
//! links the driver calls it.

use std::future::{Future, IntoFuture};
use std::path::Path;
use std::sync::Arc;

use openshell_supervisor_control::SharedSupervision;

use crate::launches::{Front, Launches};
use crate::{
    ApiControl, Notices, SubstrateComputeDriver, config, endpoint, frontapi, jwt, leaf, plan,
    registry, tickets,
};

type Error = Box<dyn std::error::Error + Send + Sync>;

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// The two listeners of the driver, each one bound and with its TLS.
struct Listeners {
    /// The endpoint of the agents. A client shows no certificate.
    endpoint: endpoint::Listener,
    /// The answers to the front of the supervisor pool. A client shows a
    /// certificate of the CA of `relay.front_ca_file`.
    api: endpoint::Listener,
    /// The text of `relay.front_ca_file`, from the one read that gave `api`
    /// its roots.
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
    let front_ca = read(&relay.front_ca_file)?;
    let api_tls = frontapi::tls(
        chain.as_bytes(),
        chain_key.as_bytes(),
        &network.launch_host,
        front_ca.as_bytes(),
    )
    .map_err(|e| format!("{}: {}", relay.front_ca_file.display(), of_files(e)))?;
    // Both binds come first: the task of a `Listener` keeps its port.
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

/// The driver and the server of its two listeners: the endpoint of the
/// agents, and the answers to the front of the supervisor pool. The
/// listeners are bound and the state directory is checked against
/// Substrate. The caller runs the server: a start needs it, and it ends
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

    let control = ApiControl::new(&config.control)?;
    let driver =
        SubstrateComputeDriver::new(config, gateway, key, Arc::new(control), launches.clone());
    driver.recover().await;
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
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;

    use super::*;
    use crate::frontapi::tests::client;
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

    /// A deployment whose two listeners take a free port each.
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
        let (network, relay) = (&mut config.network, &mut config.relay);
        network.launch_host = "driver.test".to_string();
        network.launch_listen = "127.0.0.1:0".to_string();
        network.launch_tls_cert_file = file("tls.crt", &certificate);
        network.launch_tls_key_file = file("tls.key", &key);
        relay.api_listen = "127.0.0.1:0".to_string();
        relay.front_ca_file = file("front-ca.crt", &front_ca.0);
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

        // Each listener serves one page. Its port.
        let app = || Router::new().route("/", get(async || "an answer"));
        let serve = |listener: endpoint::Listener| {
            let port = axum::serve::Listener::local_addr(&listener).unwrap().port();
            tokio::spawn(async move { axum::serve(listener, app()).await.unwrap() });
            port
        };
        let (endpoint, api) = (serve(listeners.endpoint), serve(listeners.api));
        let ask = async |port: u16, identity: Option<reqwest::Identity>| {
            let root = reqwest::Certificate::from_pem(certificate.as_bytes()).unwrap();
            let mut client = reqwest::Client::builder()
                .use_rustls_tls()
                .add_root_certificate(root)
                .resolve("driver.test", ([127, 0, 0, 1], port).into());
            if let Some(identity) = identity {
                client = client.identity(identity);
            }
            let url = format!("https://driver.test:{port}/");
            let answer = client.build().unwrap().get(url).send().await;
            answer
                .map(|answer| answer.status())
                .map_err(|e| e.to_string())
        };

        // The front, with a certificate of its CA.
        assert_eq!(ask(api, Some(client(&front_ca))).await, Ok(StatusCode::OK));
        // An agent, with the certificate that the driver signed for it, and
        // a client with no certificate: no TLS handshake ends.
        for identity in [Some(client(&agents_ca)), None] {
            let refused = ask(api, identity).await;
            assert!(refused.is_err(), "{refused:?}");
        }
        // The listener goes on after a client that it refused.
        assert_eq!(ask(api, Some(client(&front_ca))).await, Ok(StatusCode::OK));
        // An agent shows no certificate to the endpoint.
        assert_eq!(ask(endpoint, None).await, Ok(StatusCode::OK));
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
