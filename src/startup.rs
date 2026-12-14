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
    let front_ca = read(&relay.front_ca_file)?;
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
    let launches = Launches::new(
        supervision,
        registry.clone(),
        tickets.clone(),
        notices.clone(),
        issuer,
        Front {
            host: relay.front_host.clone(),
            port: relay.front_port,
            ca_pem: front_ca.clone(),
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
    // The front verifies the driver with the certificate of the endpoint.
    let api_tls = frontapi::tls(
        chain.as_bytes(),
        chain_key.as_bytes(),
        &network.launch_host,
        front_ca.as_bytes(),
    )
    .map_err(|e| format!("{}: {}", relay.front_ca_file.display(), of_files(e)))?;
    let endpoint_listener = endpoint::Listener::new(
        tokio::net::TcpListener::bind(&network.launch_listen)
            .await
            .map_err(|e| format!("{}: {e}", network.launch_listen))?,
        endpoint_tls,
    )?;
    tracing::info!(listen = %network.launch_listen, "serving the endpoint of the agents");
    let api_listener = endpoint::Listener::new(
        tokio::net::TcpListener::bind(&relay.api_listen)
            .await
            .map_err(|e| format!("{}: {e}", relay.api_listen))?,
        api_tls,
    )?;
    tracing::info!(listen = %relay.api_listen, "serving the front of the supervisor pool");

    let control = ApiControl::new(&config.control)?;
    let driver =
        SubstrateComputeDriver::new(config, gateway, key, Arc::new(control), launches.clone());
    driver.recover().await;
    let endpoint_server = axum::serve(endpoint_listener, endpoint::router(endpoint)).into_future();
    let api_server = axum::serve(api_listener, frontapi::router(launches)).into_future();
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
    // A linked gateway builds its driver in a future that must be Send.
    #[test]
    fn start_is_send() {
        fn send<T: Send>(_: T) {}
        let supervision = openshell_supervisor_control::SharedSupervision::new();
        send(super::start(std::path::Path::new(""), supervision));
    }
}
