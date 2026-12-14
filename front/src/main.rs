// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The front of OpenShell's supervisor pool for actors. The relay of an
//! actor reaches it through Substrate's egress. It ends the outer mTLS, asks
//! the driver whether the client's certificate may have the route, and
//! splices the connection to the member that owns the route. It cannot read
//! the inner TLS between the runtime and the member.

mod api;
mod front;
mod log;
mod preface;
mod table;
#[cfg(test)]
mod tests;
mod tls;

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio_rustls::rustls::pki_types::pem::PemObject as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::api::Api;
use crate::front::{Config, Front};
use crate::log::Log;

#[derive(Parser)]
#[command(about, version)]
struct Args {
    #[arg(long, default_value = "0.0.0.0:8443")]
    listen: SocketAddr,
    /// The front's server certificate and key, PEM.
    #[arg(long)]
    tls_cert: PathBuf,
    #[arg(long)]
    tls_key: PathBuf,
    /// The only trust for the client certificates of runtimes, PEM.
    #[arg(long)]
    client_ca: PathBuf,
    /// The driver's API, host:port. The host is the name in its certificate.
    #[arg(long, env = "DRIVER_FRONT_API")]
    driver_api: String,
    /// The trust for the certificate of the driver's API, PEM.
    #[arg(long)]
    driver_ca: PathBuf,
    /// The front's client certificate and key for the driver's API, PEM.
    #[arg(long)]
    driver_cert: PathBuf,
    #[arg(long)]
    driver_key: PathBuf,
    /// The runtime port of the members. No other port is dialed.
    #[arg(long, default_value_t = 5500)]
    member_port: u16,
    /// From the end of the TLS handshake to the reply at the client.
    #[arg(long, default_value_t = 1500)]
    open_deadline_ms: u64,
    /// A port that says ready. An open port means that the front reached
    /// the driver's API one time since its start, and nothing more. A
    /// connection to it gets the close. With no address the front has no
    /// such port.
    #[arg(long, env = "FRONT_READY_LISTEN")]
    ready_listen: Option<SocketAddr>,
    /// A control for a test on a cluster. The pairs of a route stay open
    /// when the driver names a greater epoch for it, and the log has a
    /// `would_close` line for each one. The environment value is `true` or
    /// `false`.
    #[cfg(feature = "test-control")]
    #[arg(long, env = "FRONT_KEEP_OLDER_PAIRS")]
    keep_older_pairs: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    let log = Log::new(|line| println!("{line}"));
    // The setting of a control that this build does not have.
    #[cfg(not(feature = "test-control"))]
    if std::env::var_os("FRONT_KEEP_OLDER_PAIRS").is_some() {
        let cause = "FRONT_KEEP_OLDER_PAIRS is set, and this build has no test control";
        log.line("fatal").kv("cause", cause).emit();
        return ExitCode::FAILURE;
    }
    match serve(Args::parse(), log.clone()).await {
        Ok(code) => code,
        Err(error) => {
            log.line("fatal").kv("cause", error).emit();
            ExitCode::FAILURE
        }
    }
}

async fn serve(args: Args, log: Log) -> io::Result<ExitCode> {
    let server = tls::server(
        certificates(&args.tls_cert)?,
        key(&args.tls_key)?,
        certificates(&args.client_ca)?,
    )?;
    let client = tls::client(
        certificates(&args.driver_ca)?,
        certificates(&args.driver_cert)?,
        key(&args.driver_key)?,
    )?;
    let api = Api::new(&args.driver_api, client)?;
    let config = Config {
        member_port: args.member_port,
        open_deadline: Duration::from_millis(args.open_deadline_ms),
        ready_listen: args.ready_listen,
        #[cfg(feature = "test-control")]
        keep_older_pairs: args.keep_older_pairs,
        ..Config::default()
    };
    let listener = TcpListener::bind(args.listen).await?;
    let line = log
        .line("listening")
        .kv("address", listener.local_addr()?)
        .kv("driver_api", &args.driver_api)
        .kv("member_port", args.member_port)
        .kv("open_deadline_ms", args.open_deadline_ms);
    #[cfg(feature = "test-control")]
    let line = line.kv("keep_older_pairs", config.keep_older_pairs);
    #[cfg(not(feature = "test-control"))]
    let line = line.kv("test_control", "off");
    line.emit();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let shutdown = async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    };
    let front = Front::new(config, server, api, log);
    // The log has the cause of an end that is not the shutdown.
    Ok(match front.run(listener, shutdown).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    })
}

fn certificates(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect)
        .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))
}

fn key(path: &Path) -> io::Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_file(path)
        .map_err(|error| io::Error::other(format!("{}: {error}", path.display())))
}
