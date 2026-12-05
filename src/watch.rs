// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The sandbox watch. `ateapi.Control` has no streaming watch RPC, so the
//! driver polls `ListActors`, maps each actor with `conditions`, compares
//! the result with the poll before and emits what changed. The loop holds
//! the reader only, so it cannot change an actor.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use openshell_core::proto::compute::v1::{
    DriverSandbox, WatchSandboxesDeletedEvent, WatchSandboxesEvent, WatchSandboxesSandboxEvent,
    watch_sandboxes_event,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_stream::{Stream, wrappers::ReceiverStream};
use tonic::Status;

use crate::conditions::actor_to_driver_sandbox;
use crate::registry::Registry;
use crate::substrate::{self, ActorReader};
use crate::{ateapi, template};

/// The time between two polls.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Bounded channel capacity for the watch stream.
const CHANNEL_BUFFER: usize = 64;

pub(crate) type WatchStream =
    Pin<Box<dyn Stream<Item = Result<WatchSandboxesEvent, Status>> + Send>>;

/// The actors of `oshl-` templates: this driver's, and for the half minute
/// a golden snapshot takes, the reconciler's golden actor too. The gateway
/// drops an id it does not know.
pub(crate) async fn driver_actors(
    reader: &dyn ActorReader,
    atespace: &str,
) -> Result<Vec<ateapi::Actor>, Status> {
    let mut actors = substrate::list_atespace_actors(reader, atespace).await?;
    actors.retain(|a| {
        a.actor_template
            .as_ref()
            .is_some_and(|t| t.name.starts_with(template::NAME_PREFIX))
    });
    Ok(actors)
}

/// A stream of the changes to the driver's sandboxes, from a loop that ends
/// when the stream is dropped or `closing` turns true. `deleting` names the
/// sandboxes `delete_sandbox` was asked to delete. `runs_behind_a_stop` gets
/// the name of each actor that runs although the gateway stopped it, at each
/// poll.
pub(crate) fn stream(
    reader: Arc<dyn ActorReader>,
    atespace: String,
    registry: Arc<Registry>,
    mut deleting: broadcast::Receiver<String>,
    mut closing: watch::Receiver<bool>,
    runs_behind_a_stop: impl Fn(String) + Send + 'static,
) -> WatchStream {
    let (tx, rx) = mpsc::channel(CHANNEL_BUFFER);
    let poll = async move {
        let mut prior: HashMap<String, DriverSandbox> = HashMap::new();
        loop {
            if tx.is_closed() {
                return;
            }
            let actors = match driver_actors(&*reader, &atespace).await {
                Ok(actors) => actors,
                Err(status) => {
                    tracing::warn!(?status, "ListActors poll failed; retrying");
                    if sleep_or_closed(&tx).await {
                        return;
                    }
                    continue;
                }
            };
            let names = registry.names();
            let stopped = registry.stopped();
            for a in &actors {
                let name = a
                    .metadata
                    .as_ref()
                    .map(|m| m.name.clone())
                    .unwrap_or_default();
                let running =
                    a.status.as_ref().map(|s| s.state()) == Some(ateapi::ActorState::Running);
                if running && stopped.contains(&name) {
                    runs_behind_a_stop(name);
                }
            }
            let current: HashMap<String, DriverSandbox> = actors
                .iter()
                .map(|a| {
                    let sandbox = actor_to_driver_sandbox(a, &names, &stopped);
                    (sandbox.id.clone(), sandbox)
                })
                .collect();

            loop {
                match deleting.try_recv() {
                    Ok(id) => {
                        prior.entry(id.clone()).or_insert_with(|| DriverSandbox {
                            id,
                            ..Default::default()
                        });
                    }
                    Err(broadcast::error::TryRecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "the watch loop missed deleted sandboxes");
                    }
                    Err(_) => break,
                }
            }
            for evt in events(&prior, &current) {
                if tx.send(Ok(evt)).await.is_err() {
                    return;
                }
            }
            prior = current;
            if sleep_or_closed(&tx).await {
                return;
            }
        }
    };
    tokio::spawn(async move {
        tokio::select! {
            () = poll => {}
            _ = closing.wait_for(|closing| *closing) => {}
        }
    });

    Box::pin(ReceiverStream::new(rx))
}

/// The events one poll owes the gateway: a deleted event for each sandbox of
/// `prior` that `current` lacks, then a sandbox event for each new or changed
/// one.
fn events(
    prior: &HashMap<String, DriverSandbox>,
    current: &HashMap<String, DriverSandbox>,
) -> Vec<WatchSandboxesEvent> {
    let deleted = prior
        .keys()
        .filter(|id| !current.contains_key(*id))
        .map(|id| {
            watch_sandboxes_event::Payload::Deleted(WatchSandboxesDeletedEvent {
                sandbox_id: id.clone(),
            })
        });
    let changed = current
        .iter()
        .filter(|(id, sandbox)| prior.get(*id) != Some(*sandbox))
        .map(|(_, sandbox)| {
            watch_sandboxes_event::Payload::Sandbox(WatchSandboxesSandboxEvent {
                sandbox: Some(sandbox.clone()),
            })
        });
    deleted
        .chain(changed)
        .map(|payload| WatchSandboxesEvent {
            payload: Some(payload),
        })
        .collect()
}

/// True when the watch stream's receiver went away during the poll interval.
async fn sleep_or_closed<T>(tx: &mpsc::Sender<T>) -> bool {
    tokio::select! {
        () = tx.closed() => true,
        () = tokio::time::sleep(POLL_INTERVAL) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn actor(name: &str) -> ateapi::Actor {
        ateapi::Actor {
            metadata: Some(ateapi::ResourceMetadata {
                name: name.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn events_report_a_deleted_sandbox_no_poll_saw() {
        let listed = actor_to_driver_sandbox(&actor("listed"), &HashMap::new(), &HashSet::new());
        // What the watch loop holds once delete_sandbox named both.
        let named = |id: &str| DriverSandbox {
            id: id.to_string(),
            ..Default::default()
        };
        let prior = HashMap::from([
            ("listed".to_string(), named("listed")),
            ("gone".to_string(), named("gone")),
        ]);
        let current = HashMap::from([("listed".to_string(), listed.clone())]);

        let events = events(&prior, &current);
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(matches!(
            &events[0].payload,
            Some(watch_sandboxes_event::Payload::Deleted(d)) if d.sandbox_id == "gone"
        ));
        assert!(matches!(
            &events[1].payload,
            Some(watch_sandboxes_event::Payload::Sandbox(s)) if s.sandbox.as_ref() == Some(&listed)
        ));
    }
}
