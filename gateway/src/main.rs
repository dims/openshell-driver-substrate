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
    ComputeDriverBuildContext, ComputeDriverFactory, ComputeDriverInstance,
    ComputeDriverRegistration, ComputeDriverRegistry,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const DRIVER: &str = "substrate";

/// `[openshell.drivers.substrate]` of the gateway's configuration file.
#[derive(Default, serde::Deserialize)]
struct Table {
    /// The driver's configuration file; `src/config.rs` of the driver names
    /// its values.
    config_file: Option<PathBuf>,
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
                "the substrate driver needs [openshell.gateway.gateway_jwt]: it runs a sandbox only on a launch the gateway signs",
            ));
        }
        let table: Table = context.driver_config()?;
        let config_file = table.config_file.ok_or_else(|| {
            Error::config(format!("[openshell.drivers.{DRIVER}] has no config_file"))
        })?;
        let (driver, endpoint_server) = startup::start(&config_file)
            .await
            .map_err(|e| Error::config(e.to_string()))?;
        self.endpoint_server
            .try_send(tokio::spawn(endpoint_server))
            .map_err(|_| Error::config("the gateway built the substrate driver two times"))?;
        Ok(ComputeDriverInstance::InProcess(Arc::new(driver)))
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
