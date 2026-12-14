// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Standalone binary serving `openshell.compute.v1.ComputeDriver` over a
//! Unix socket. Point an unmodified OpenShell gateway at the socket (the
//! same out-of-process pattern its in-tree Docker/Podman/Kubernetes
//! drivers use) to hand it Substrate as a compute backend.

use std::path::PathBuf;

use clap::Parser;
use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
use openshell_driver_substrate::startup;

#[derive(Parser)]
#[command(name = "openshell-driver-substrate")]
struct Args {
    /// Unix socket to serve the compute-driver gRPC service on.
    #[arg(long, env = "OPENSHELL_COMPUTE_DRIVER_SOCKET")]
    bind_socket: PathBuf,

    /// Configuration file (TOML); `src/config.rs` names its values.
    #[arg(long, env = "SUBSTRATE_DRIVER_CONFIG")]
    config: PathBuf,

    #[arg(long, env = "OPENSHELL_LOG_LEVEL", default_value = "info")]
    log_level: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(&args.log_level))
        .init();
    // The kubelet's stop. The driver is PID 1 in its container, where a
    // signal with no handler does nothing. The handler is there before the
    // startup calls, so a signal during them stops the driver after them.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    let (driver, endpoint_server) = startup::start(&args.config).await?;

    if let Some(parent) = args.bind_socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A stale socket from an earlier run is removed; a live one is not.
    if tokio::net::UnixStream::connect(&args.bind_socket)
        .await
        .is_ok()
    {
        return Err(format!("{} is already served", args.bind_socket.display()).into());
    }
    let _ = std::fs::remove_file(&args.bind_socket);
    let listener = tokio::net::UnixListener::bind(&args.bind_socket)?;
    tracing::info!(socket = %args.bind_socket.display(), "starting openshell-driver-substrate");

    // Reflection, so grpcurl needs no proto files. v1alpha serves older clients.
    let reflection = || {
        tonic_reflection::server::Builder::configure()
            .register_encoded_file_descriptor_set(openshell_core::FILE_DESCRIPTOR_SET)
            .with_service_name("openshell.compute.v1.ComputeDriver")
    };
    let watches = driver.clone();
    let stopping = async move {
        sigterm.recv().await;
        tracing::info!("SIGTERM: ending the watch streams, then the calls in flight finish");
        watches.close_watches();
    };
    let grpc_server = tonic::transport::Server::builder()
        .add_service(ComputeDriverServer::new(driver))
        .add_service(reflection().build_v1()?)
        .add_service(reflection().build_v1alpha()?)
        .serve_with_incoming_shutdown(
            tokio_stream::wrappers::UnixListenerStream::new(listener),
            stopping,
        );
    tokio::select! {
        result = grpc_server => result?,
        result = endpoint_server => {
            result?;
            return Err("the endpoint of the agents stopped".into());
        }
    }
    Ok(())
}
