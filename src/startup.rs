// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The start of the driver from its configuration file. The standalone
//! binary and a gateway that links the driver both call it.

use std::future::{Future, IntoFuture};
use std::path::Path;
use std::sync::Arc;

use crate::{
    ApiControl, Notices, SubstrateComputeDriver, config, endpoint, jwt, plan, registry, tickets,
};

type Error = Box<dyn std::error::Error + Send + Sync>;

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// The driver and the server of the endpoint of the agents. The listener is
/// bound and the state directory is checked against Substrate. The caller
/// runs the server: a start needs it, and it ends only on a failure.
pub async fn start(
    config_file: &Path,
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
        endpoint: format!("https://{}:{}", network.gateway_host, network.gateway_port),
        tls_ca_pem: network.gateway_ca_file.as_deref().map(read).transpose()?,
        tls_server_name: Some(network.gateway_host.clone()),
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
    let endpoint = Arc::new(endpoint::Endpoint {
        atespace: config.substrate.atespace.clone(),
        verifier,
        registry: registry.clone(),
        tickets: tickets.clone(),
        notices: notices.clone(),
        key: key.clone(),
    });
    let (certificate, certificate_key) =
        (&network.launch_tls_cert_file, &network.launch_tls_key_file);
    let endpoint_tls = endpoint::tls(
        read(certificate)?.as_bytes(),
        read(certificate_key)?.as_bytes(),
        &network.launch_host,
    )
    .map_err(|e| {
        format!(
            "{}, {}: {e}",
            certificate.display(),
            certificate_key.display()
        )
    })?;
    let endpoint_listener = endpoint::Listener::new(
        tokio::net::TcpListener::bind(&network.launch_listen)
            .await
            .map_err(|e| format!("{}: {e}", network.launch_listen))?,
        endpoint_tls,
    )?;
    tracing::info!(listen = %network.launch_listen, "serving the endpoint of the agents");

    let control = ApiControl::new(&config.control)?;
    let driver = SubstrateComputeDriver::new(
        config,
        gateway,
        key,
        Arc::new(control),
        tickets,
        registry,
        notices,
    );
    match driver.reap_orphans().await {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            count = n,
            "removed the state of actors that no longer exist"
        ),
        Err(status) => {
            tracing::warn!(%status, "could not check the state directory against Substrate; keeping it");
        }
    }
    let endpoint_server = axum::serve(endpoint_listener, endpoint::router(endpoint)).into_future();
    Ok((driver, endpoint_server))
}

#[cfg(test)]
mod tests {
    // A linked gateway builds its driver in a future that must be Send.
    #[test]
    fn start_is_send() {
        fn send<T: Send>(_: T) {}
        send(super::start(std::path::Path::new("")));
    }
}
