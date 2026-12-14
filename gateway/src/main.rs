// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The OpenShell gateway with the Substrate driver linked in, as OpenShell's
//! own gateway binary links its Kubernetes driver. The gateway selects it by
//! `compute_driver = "substrate"`.

use std::path::PathBuf;
use std::sync::Arc;

use openshell_core::{Error, Result};
use openshell_driver_substrate::startup;
use openshell_server::{
    ComputeDriverBuildContext, ComputeDriverConfigContext, ComputeDriverFactory,
    ComputeDriverInstance, ComputeDriverRegistration, ComputeDriverRegistry,
};
use openshell_supervisor_control::deliver_credentials;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

mod token;

const DRIVER: &str = "substrate";

/// `[openshell.drivers.substrate]` of the gateway's configuration file.
#[derive(Default, serde::Deserialize)]
struct Table {
    /// The driver's configuration file; `src/config.rs` of the driver names
    /// its values.
    config_file: Option<PathBuf>,
    /// The namespace of the supervisor pods.
    supervisor_namespace: Option<String>,
    /// The Secret there that the supervisor pods mount as their token.
    supervisor_token_secret: Option<String>,
}

fn required<T>(value: Option<T>, key: &str) -> Result<T> {
    value.ok_or_else(|| Error::config(format!("[openshell.drivers.{DRIVER}] has no {key}")))
}

struct Factory {
    /// Takes the server of the endpoint of the agents to `main`.
    endpoint_server: mpsc::Sender<JoinHandle<std::io::Result<()>>>,
}

#[async_trait::async_trait]
impl ComputeDriverFactory for Factory {
    async fn build(&self, context: ComputeDriverBuildContext<'_>) -> Result<ComputeDriverInstance> {
        // The driver refuses a create or start that the gateway did not sign.
        if !context.gateway_launch_signing_enabled() {
            return Err(Error::config(
                "the substrate driver runs a sandbox only on a launch the gateway signs: configure openshell.gateway.gateway_jwt or the package-managed local signing keys",
            ));
        }
        let table: Table = context.driver_config()?;
        let config_file = required(table.config_file, "config_file")?;
        let filled = |name: Option<String>| name.filter(|name| !name.is_empty());
        let namespace = required(filled(table.supervisor_namespace), "supervisor_namespace")?;
        let secret = required(
            filled(table.supervisor_token_secret),
            "supervisor_token_secret",
        )?;
        // Each launch of the driver puts an instance into the gateway's pool.
        let (driver, endpoint_server) = startup::start(&config_file, context.shared_supervision())
            .await
            .map_err(|e| Error::execution(e.to_string()))?;
        // This client makes aws-lc-rs the TLS provider of the process when it has none.
        let secrets = token::secrets(&namespace).map_err(Error::config)?;
        // The gateway hosts the supervisor pool from this call on.
        tokio::spawn(deliver_credentials(
            context.shared_supervision().credentials(),
            context.shutdown_receiver(),
            token::RETRY,
            move |credential| {
                let (secrets, secret) = (secrets.clone(), secret.clone());
                async move { token::write(&secrets, &secret, &credential).await }
            },
        ));
        self.endpoint_server
            .try_send(tokio::spawn(endpoint_server))
            .map_err(|_| {
                Error::execution("nothing takes the server of the endpoint of the agents")
            })?;
        Ok(ComputeDriverInstance::InProcess(Arc::new(driver)))
    }

    fn uses_shared_supervision(&self, _context: ComputeDriverConfigContext<'_>) -> Result<bool> {
        Ok(true)
    }
}

#[tokio::main]
async fn main() -> miette::Result<()> {
    let (endpoint_server, mut built) = mpsc::channel(1);
    let mut drivers = ComputeDriverRegistry::new();
    drivers.install(ComputeDriverRegistration::new(
        DRIVER,
        0,
        None,
        Factory { endpoint_server },
    )?)?;
    // No start works without the endpoint, so its end ends the gateway. The
    // server ends only by a panic, which the join reports.
    let endpoint_stopped = async {
        match built.recv().await {
            Some(server) => server.await,
            // A command that builds no driver.
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        result = openshell_server::cli::run_cli_with_compute_drivers(drivers) => result,
        result = endpoint_stopped => Err(miette::miette!("the endpoint of the agents stopped: {result:?}")),
    }
}
