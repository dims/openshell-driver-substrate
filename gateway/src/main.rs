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
use openshell_supervisor_control::{SupervisorCredential, deliver_credentials};
use tokio::sync::{mpsc, watch};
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

/// The two tasks of the driver. `main` watches both.
struct Tasks {
    /// The server of the listeners of the driver. It has no shutdown.
    server: JoinHandle<std::io::Result<()>>,
    /// The delivery of the supervisor token: [`delivery`].
    credentials: JoinHandle<bool>,
}

struct Factory {
    /// Takes the tasks of the driver to `main`.
    tasks: mpsc::Sender<Tasks>,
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
        // This client makes aws-lc-rs the TLS provider of the process when it has none.
        let secrets = token::secrets(&namespace).map_err(Error::config)?;
        // The place for the tasks, before the start: with no place, the
        // driver does not start.
        let tasks = self
            .tasks
            .try_reserve()
            .map_err(|_| Error::execution("nothing takes the tasks of the driver"))?;
        // The last step that can fail. A start that fails keeps no listener,
        // and the two tasks start after it. Each launch of the driver puts
        // an instance into the gateway's pool.
        let (driver, server) = startup::start(&config_file, context.shared_supervision())
            .await
            .map_err(|e| Error::execution(e.to_string()))?;
        // The gateway hosts the supervisor pool from this call on.
        let credentials = tokio::spawn(delivery(
            context.shared_supervision().credentials(),
            context.shutdown_receiver(),
            move |credential| {
                let (secrets, secret) = (secrets.clone(), secret.clone());
                async move { token::write(&secrets, &secret, &credential).await }
            },
        ));
        tasks.send(Tasks {
            server: tokio::spawn(server),
            credentials,
        });
        Ok(ComputeDriverInstance::InProcess(Arc::new(driver)))
    }

    fn uses_shared_supervision(&self, _context: ComputeDriverConfigContext<'_>) -> Result<bool> {
        Ok(true)
    }
}

/// Delivers the supervisor token as `deliver_credentials` does. Returns
/// whether the gateway was at its shutdown when the delivery ended: an end
/// with no shutdown is a failure.
async fn delivery<F, Fut>(
    credentials: watch::Receiver<Option<SupervisorCredential>>,
    shutdown: watch::Receiver<bool>,
    deliver: F,
) -> bool
where
    F: FnMut(SupervisorCredential) -> Fut,
    Fut: Future<Output = std::result::Result<(), String>>,
{
    deliver_credentials(credentials, shutdown.clone(), token::RETRY, deliver).await;
    // The gateway sends `true` at its shutdown, and its sender goes when its
    // server returns. This says that the shutdown is under way now. It does
    // not say why the delivery ended: a publisher that goes at the time of
    // a shutdown ends it too.
    *shutdown.borrow() || shutdown.has_changed().is_err()
}

/// Waits for a failure of a task of the driver that `built` hands over, and
/// names the task. It does not return when no driver is built.
async fn failure(mut built: mpsc::Receiver<Tasks>) -> String {
    let Some(Tasks {
        mut server,
        credentials,
    }) = built.recv().await
    else {
        // A command that builds no driver, or a build that failed: the CLI
        // has the result.
        return std::future::pending().await;
    };
    let of_server =
        |result| format!("the server of the listeners of the driver stopped: {result:?}");
    let at_shutdown = tokio::select! {
        // Each end of the server is a failure: it comes first when both
        // are ready.
        biased;
        result = &mut server => return of_server(result),
        at_shutdown = credentials => at_shutdown,
    };
    match at_shutdown {
        // No failure. The server has no shutdown: it stays under watch.
        Ok(true) => of_server(server.await),
        Ok(false) => {
            "the delivery of the supervisor token stopped with no shutdown of the gateway".into()
        }
        Err(err) => format!("the delivery of the supervisor token stopped: {err}"),
    }
}

#[tokio::main]
async fn main() -> miette::Result<()> {
    let (tasks, built) = mpsc::channel(1);
    let mut drivers = ComputeDriverRegistry::new();
    drivers.install(ComputeDriverRegistration::new(
        DRIVER,
        0,
        None,
        Factory { tasks },
    )?)?;
    // No start works without the server of the driver, and no supervisor pod
    // gets a new token without the delivery: a failure of one ends the
    // gateway, also when the CLI ends at the same time.
    tokio::select! {
        biased;
        failure = failure(built) => Err(miette::miette!("{failure}")),
        result = openshell_server::cli::run_cli_with_compute_drivers(drivers) => result,
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Waker};
    use std::time::Duration;

    use openshell_core::jwt::SecretJwt;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use super::*;

    /// A step that does not end fails the test.
    const LIMIT: Duration = Duration::from_secs(10);
    const OF_SERVER: &str = "the server of the listeners of the driver stopped: ";
    const OF_DELIVERY: &str = "the delivery of the supervisor token stopped";

    /// A delivery that works.
    async fn delivers(_: SupervisorCredential) -> std::result::Result<(), String> {
        Ok(())
    }

    async fn panics(_: SupervisorCredential) -> std::result::Result<(), String> {
        panic!("a panic of the delivery")
    }

    /// The publisher of a supervisor token, the shutdown of a gateway, and
    /// the task that delivers the token with `deliver`.
    fn delivery_with<Fut>(
        deliver: fn(SupervisorCredential) -> Fut,
    ) -> (
        watch::Sender<Option<SupervisorCredential>>,
        watch::Sender<bool>,
        JoinHandle<bool>,
    )
    where
        Fut: Future<Output = std::result::Result<(), String>> + Send + 'static,
    {
        let credential = SupervisorCredential {
            token: SecretJwt::parse("token").unwrap(),
            expires_at: 0,
        };
        let (publisher, credentials) = watch::channel(Some(credential));
        let (shutdown, at_shutdown) = watch::channel(false);
        let task = tokio::spawn(delivery(credentials, at_shutdown, deliver));
        (publisher, shutdown, task)
    }

    /// A shutdown of the gateway: it sends `true`, or only its sender goes.
    /// The sender that stays.
    fn shut_down(shutdown: watch::Sender<bool>, sends: bool) -> Option<watch::Sender<bool>> {
        if !sends {
            return None;
        }
        shutdown.send_replace(true);
        Some(shutdown)
    }

    /// Waits for the end of `task`.
    async fn ended<T>(task: &JoinHandle<T>) {
        let ended = async {
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
        };
        timeout(LIMIT, ended).await.expect("the task ends");
    }

    /// The two tasks, as the factory hands them to `main`.
    fn built(
        server: JoinHandle<std::io::Result<()>>,
        credentials: JoinHandle<bool>,
    ) -> mpsc::Receiver<Tasks> {
        let (tasks, built) = mpsc::channel(1);
        let tasks = tasks.try_send(Tasks {
            server,
            credentials,
        });
        assert!(tasks.is_ok());
        built
    }

    /// The failure that `main` gets for the two tasks.
    async fn failure_of(
        server: JoinHandle<std::io::Result<()>>,
        credentials: JoinHandle<bool>,
    ) -> String {
        let failure = timeout(LIMIT, failure(built(server, credentials))).await;
        failure.expect("a failure of a task")
    }

    #[tokio::test]
    async fn each_end_of_the_server_is_the_failure_of_the_server() {
        let ends = [
            (tokio::spawn(async { Ok(()) }), "Ok(Ok(()))"),
            (
                tokio::spawn(async { Err(std::io::Error::other("no socket")) }),
                "no socket",
            ),
            (
                tokio::spawn(async { panic!("a panic of the server") }),
                "a panic of the server",
            ),
        ];
        for (server, result) in ends {
            let (_publisher, _shutdown, credentials) = delivery_with(delivers);
            let failure = failure_of(server, credentials).await;
            assert!(
                failure.starts_with(OF_SERVER) && failure.contains(result),
                "{failure}"
            );
        }
    }

    #[tokio::test]
    async fn an_end_of_the_delivery_with_no_shutdown_is_the_failure_of_the_delivery() {
        // The publisher of the token goes.
        let (publisher, _shutdown, credentials) = delivery_with(delivers);
        drop(publisher);
        let failure = failure_of(tokio::spawn(std::future::pending()), credentials).await;
        assert_eq!(
            failure,
            format!("{OF_DELIVERY} with no shutdown of the gateway")
        );

        // The delivery panics.
        let (_publisher, _shutdown, credentials) = delivery_with(panics);
        let failure = failure_of(tokio::spawn(std::future::pending()), credentials).await;
        assert!(
            failure.starts_with(&format!("{OF_DELIVERY}: "))
                && failure.contains("a panic of the delivery"),
            "{failure}"
        );
    }

    #[tokio::test]
    async fn the_failure_names_the_server_when_both_tasks_failed() {
        let (publisher, _shutdown, credentials) = delivery_with(delivers);
        drop(publisher);
        let server = tokio::spawn(async { Ok(()) });
        // Both are over before the monitor runs.
        ended(&credentials).await;
        ended(&server).await;
        let failure = failure_of(server, credentials).await;
        assert_eq!(failure, format!("{OF_SERVER}Ok(Ok(()))"));
    }

    #[tokio::test]
    async fn the_server_stays_under_watch_after_a_shutdown_ended_the_delivery() {
        for sends in [true, false] {
            let (_publisher, shutdown, credentials) = delivery_with(delivers);
            let _stays = shut_down(shutdown, sends);
            // The delivery is over before the monitor runs.
            ended(&credentials).await;
            let (end, at_end) = oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                let _ = at_end.await;
                Err(std::io::Error::other("no socket"))
            });
            let mut failure = pin!(failure(built(server, credentials)));
            // The end of the delivery is no failure.
            let mut context = Context::from_waker(Waker::noop());
            assert!(failure.as_mut().poll(&mut context).is_pending(), "{sends}");
            end.send(()).unwrap();
            let failure = timeout(LIMIT, failure)
                .await
                .expect("a failure of the server");
            assert!(
                failure.starts_with(OF_SERVER) && failure.contains("no socket"),
                "{sends}: {failure}"
            );
        }
    }

    #[tokio::test]
    async fn no_driver_is_no_failure() {
        let (tasks, built) = mpsc::channel(1);
        drop(tasks);
        let mut failure = pin!(failure(built));
        let mut context = Context::from_waker(Waker::noop());
        assert!(failure.as_mut().poll(&mut context).is_pending());
    }
}
