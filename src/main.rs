// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Standalone binary serving `openshell.compute.v1.ComputeDriver` over a
//! Unix socket. Point an unmodified OpenShell gateway at the socket (the
//! same out-of-process pattern its in-tree Docker/Podman/Kubernetes
//! drivers use) to hand it Substrate as a compute backend.

use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
use openshell_driver_substrate::{
    ApiConfig, ApiControl, SubstrateComputeConfig, SubstrateComputeDriver, configfile, launch,
    registry,
};

#[derive(Parser)]
#[command(name = "openshell-driver-substrate")]
struct Args {
    /// Unix socket to serve the compute-driver gRPC service on.
    #[arg(long, env = "OPENSHELL_COMPUTE_DRIVER_SOCKET")]
    bind_socket: PathBuf,

    /// gRPC endpoint of Substrate's `ate-api-server`.
    #[arg(long, env = "SUBSTRATE_API_ENDPOINT", default_value = "127.0.0.1:8080")]
    api_endpoint: String,

    /// Substrate atespace every Actor/ActorTemplate is created in.
    #[arg(long, env = "SUBSTRATE_ATESPACE", default_value = "default")]
    atespace: String,

    /// Worker labels the synthesized ActorTemplates select, as key=value pairs
    /// separated by commas. The pool they name decides the sandbox class.
    #[arg(
        long,
        env = "SUBSTRATE_WORKER_SELECTOR",
        default_value = "workload=openshell-microvm"
    )]
    worker_selector: String,

    /// Seconds to wait for a synthesized ActorTemplate's golden snapshot.
    #[arg(
        long,
        env = "SUBSTRATE_TEMPLATE_READY_TIMEOUT_SECS",
        default_value_t = 180
    )]
    template_ready_timeout_secs: u64,

    /// CA bundle verifying ate-api-server's certificate. Unset dials plaintext.
    #[arg(long, env = "SUBSTRATE_API_TLS_CA")]
    api_tls_ca: Option<PathBuf>,

    /// mTLS client certificate (pairs with --api-tls-key).
    #[arg(long, env = "SUBSTRATE_API_TLS_CERT")]
    api_tls_cert: Option<PathBuf>,

    /// mTLS client private key (pairs with --api-tls-cert).
    #[arg(long, env = "SUBSTRATE_API_TLS_KEY")]
    api_tls_key: Option<PathBuf>,

    /// TLS server-name override for ate-api-server's certificate.
    #[arg(long, env = "SUBSTRATE_API_TLS_SERVER_NAME")]
    api_tls_server_name: Option<String>,

    /// Bearer token file (e.g. a projected ServiceAccount token), read for
    /// every call.
    #[arg(long, env = "SUBSTRATE_API_BEARER_TOKEN_PATH")]
    api_bearer_token_path: Option<PathBuf>,

    /// Configuration file (TOML): the ActorTemplate fragment, the egress
    /// policy, the launch endpoint and the gateway.
    #[arg(long, env = "SUBSTRATE_DRIVER_CONFIG")]
    config: PathBuf,

    #[arg(long, env = "OPENSHELL_LOG_LEVEL", default_value = "info")]
    log_level: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(&args.log_level))
        .init();
    // The kubelet's stop. The driver is PID 1 in its container, where a
    // signal with no handler does nothing. The handler is there before the
    // startup calls, so a signal during them stops the driver after them.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    let worker_selector: std::collections::BTreeMap<String, String> = args
        .worker_selector
        .split(',')
        .filter(|kv| !kv.is_empty())
        .map(|kv| {
            kv.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .ok_or_else(|| format!("--worker-selector: {kv:?} is not key=value"))
        })
        .collect::<Result<_, _>>()?;
    if worker_selector.is_empty() {
        return Err("--worker-selector needs at least one key=value".into());
    }
    let loaded = configfile::load(&args.config)?;
    let store = Arc::new(launch::BundleStore::open(
        loaded.launch.state_dir.join("bundles"),
    )?);
    let registry = Arc::new(registry::Registry::open(
        loaded.launch.state_dir.join("sandboxes"),
    )?);
    let verifier = launch::ActorJwtVerifier::new(
        loaded.launch.issuer,
        loaded.launch.audience,
        loaded.launch.jwks_url,
        &std::fs::read(&loaded.launch.jwks_ca_file)?,
    )?;
    let service = Arc::new(launch::LaunchService {
        atespace: args.atespace.clone(),
        store: store.clone(),
        verifier,
    });
    let launch_listener = tokio::net::TcpListener::bind(&loaded.launch.listen).await?;
    tracing::info!(listen = %loaded.launch.listen, "serving the launch endpoint");

    let control = ApiControl::new(ApiConfig {
        endpoint: args.api_endpoint,
        tls_ca_path: args.api_tls_ca,
        client_cert_path: args.api_tls_cert,
        client_key_path: args.api_tls_key,
        tls_server_name: args.api_tls_server_name,
        bearer_token_path: args.api_bearer_token_path,
    })?;
    let driver = SubstrateComputeDriver::new(
        SubstrateComputeConfig {
            atespace: args.atespace,
            worker_selector,
            template_ready_timeout_secs: args.template_ready_timeout_secs,
            template_fragment: loaded.template_fragment,
            egress_rules: loaded.egress_rules,
            gateway: loaded.gateway,
            default_image: loaded.default_image,
            ..Default::default()
        },
        Arc::new(control),
        store,
        registry,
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
    let launch_server = axum::serve(launch_listener, launch::router(service)).into_future();
    tokio::select! {
        result = grpc_server => result?,
        result = launch_server => {
            result?;
            return Err("the launch endpoint stopped".into());
        }
    }
    Ok(())
}
