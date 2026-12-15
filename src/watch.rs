// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The sandbox watch. `ateapi.Control` has no streaming watch RPC, so the
//! driver polls `ListActors`, maps each actor with `conditions`, compares
//! the result with the poll before and emits what changed. An actor that
//! changed between two polls is a change, also when it maps to the same
//! sandbox as before: the gateway saw its supervisor come and go, and waits
//! for the driver. The loop holds the reader only, so it cannot change an
//! actor. It also sends on what the calls of the driver and the endpoint of
//! the agents tell it (`Notices`).

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use openshell_core::proto::compute::v1::{
    DriverPlatformEvent, DriverSandbox, WatchSandboxesDeletedEvent, WatchSandboxesEvent,
    WatchSandboxesPlatformEvent, WatchSandboxesSandboxEvent, watch_sandboxes_event,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_stream::{Stream, wrappers::ReceiverStream};
use tonic::Status;

use crate::conditions::actor_to_driver_sandbox;
use crate::driver::DRIVER_NAME;
use crate::launches::Launches;
use crate::registry::Registry;
use crate::substrate::{self, ActorReader};
use crate::tickets::Tickets;
use crate::{ateapi, shape};

/// The time between two polls.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Bounded channel capacity for the watch stream.
const CHANNEL_BUFFER: usize = 64;

/// How many notices a watch loop can fall behind between two polls.
const NOTICE_CHANNEL_BUFFER: usize = 1024;

/// The driver keeps this many characters of an agent's report and of the
/// text of a platform event.
pub(crate) const TEXT_LIMIT: usize = 1024;

/// What a poll saw of a sandbox: the version of its actor, which Substrate
/// increases at each write, and the sandbox that the gateway gets.
type Seen = (i64, DriverSandbox);

pub(crate) type WatchStream =
    Pin<Box<dyn Stream<Item = Result<WatchSandboxesEvent, Status>> + Send>>;

#[derive(Clone)]
pub(crate) enum Notice {
    /// `delete_sandbox` was asked to delete the sandbox of this id.
    Deleting(String),
    /// An event of a call that is under way, or of an agent.
    Platform(WatchSandboxesPlatformEvent),
}

/// What the calls of the driver and the endpoint of the agents tell each
/// watch loop. No watch loop is an error to ignore.
#[derive(Clone)]
pub struct Notices(broadcast::Sender<Notice>);

impl Default for Notices {
    fn default() -> Self {
        Self(broadcast::channel(NOTICE_CHANNEL_BUFFER).0)
    }
}

impl Notices {
    /// `delete_sandbox` was asked to delete the sandbox of this id. One
    /// created and deleted between two polls is in no snapshot, and the
    /// gateway waits for its deleted event.
    pub(crate) fn deleting(&self, id: &str) {
        let _ = self.0.send(Notice::Deleting(id.to_string()));
    }

    /// A platform event of the sandbox of `actor`: `Normal` for a step of a
    /// call that is under way, `Warning` for a fault.
    pub(crate) fn event(&self, actor: &str, r#type: &str, reason: &str, message: String) {
        let event = DriverPlatformEvent {
            event_time: openshell_core::time::timestamp_from_millis(openshell_core::time::now_ms())
                .ok(),
            source: DRIVER_NAME.to_string(),
            r#type: r#type.to_string(),
            reason: reason.to_string(),
            message: message.chars().take(TEXT_LIMIT).collect(),
            metadata: HashMap::new(),
        };
        let _ = self.0.send(Notice::Platform(WatchSandboxesPlatformEvent {
            sandbox_id: actor.to_string(),
            event: Some(event),
        }));
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Notice> {
        self.0.subscribe()
    }
}

/// The actors of `oshs-` templates: this driver's.
pub(crate) async fn driver_actors(
    reader: &dyn ActorReader,
    atespace: &str,
) -> Result<Vec<ateapi::Actor>, Status> {
    let mut actors = substrate::list_atespace_actors(reader, atespace).await?;
    actors.retain(|a| {
        a.actor_template
            .as_ref()
            .is_some_and(|t| shape::is_ours(&t.name))
    });
    Ok(actors)
}

/// A stream of the changes to the driver's sandboxes, from a loop that ends
/// when the stream is dropped or `closing` turns true. A poll sends the
/// platform events of `notices` first. A poll also ends, in `launches`, the
/// launch of an actor that Substrate suspended with no call of the driver.
pub(crate) fn stream(
    reader: Arc<dyn ActorReader>,
    atespace: String,
    registry: Arc<Registry>,
    tickets: Arc<Tickets>,
    launches: Arc<Launches>,
    mut notices: broadcast::Receiver<Notice>,
    mut closing: watch::Receiver<bool>,
) -> WatchStream {
    let (tx, rx) = mpsc::channel(CHANNEL_BUFFER);
    let poll = async move {
        let mut prior: HashMap<String, Seen> = HashMap::new();
        loop {
            if tx.is_closed() {
                return;
            }
            // Before the list: a delete notice counts for a list that
            // began after it, and one that comes during the list waits for
            // the next poll. A list from before the actor of the notice
            // lacks an actor that Substrate has. A platform event goes out
            // here, so a list that fails loses none.
            loop {
                match notices.try_recv() {
                    Ok(Notice::Platform(event)) => {
                        let event = WatchSandboxesEvent {
                            payload: Some(watch_sandboxes_event::Payload::PlatformEvent(event)),
                        };
                        if tx.send(Ok(event)).await.is_err() {
                            return;
                        }
                    }
                    Ok(Notice::Deleting(id)) => {
                        prior.entry(id.clone()).or_insert_with(|| {
                            let named = DriverSandbox {
                                id,
                                ..Default::default()
                            };
                            (0, named)
                        });
                    }
                    Err(broadcast::error::TryRecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "the watch loop missed notices");
                    }
                    Err(_) => break,
                }
            }
            // Before the list: a boot that begins after it is not in it.
            let before = registry.launches();
            let views = registry.views();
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
            // The records of an actor are of the moment of the list when
            // they are the same before and after it. A sample with other
            // records is not used: the next poll has the sandbox.
            let now = registry.views();
            let stable = |name: &str| views.get(name) == now.get(name);
            launches.reconcile(&before, &actors);
            let mut current: HashMap<String, Seen> = actors
                .iter()
                .filter_map(|a| {
                    let metadata = a.metadata.as_ref();
                    let name = metadata.map_or("", |m| m.name.as_str());
                    if !stable(name) {
                        return None;
                    }
                    let sandbox = actor_to_driver_sandbox(a, &tickets, now.get(name));
                    let version = metadata.map_or(0, |m| m.version);
                    Some((sandbox.id.clone(), (version, sandbox)))
                })
                .collect();

            // A sandbox whose sample is not used keeps what the poll before
            // and the notices had of it, and gets no event.
            for name in views.keys().chain(now.keys()).filter(|name| !stable(name)) {
                if let Some(seen) = prior.get(name) {
                    current.insert(name.clone(), seen.clone());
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
    prior: &HashMap<String, Seen>,
    current: &HashMap<String, Seen>,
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
        .filter(|(id, seen)| prior.get(*id) != Some(*seen))
        .map(|(_, (_, sandbox))| {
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
        let tickets = Tickets::default();
        let listed = actor_to_driver_sandbox(&actor("listed"), &tickets, None);
        // What the watch loop holds once delete_sandbox named both.
        let named = |id: &str| {
            let named = DriverSandbox {
                id: id.to_string(),
                ..Default::default()
            };
            (0, named)
        };
        let prior = HashMap::from([
            ("listed".to_string(), named("listed")),
            ("gone".to_string(), named("gone")),
        ]);
        let current = HashMap::from([("listed".to_string(), (0, listed.clone()))]);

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

    #[test]
    fn a_platform_event_keeps_the_start_of_a_long_text() {
        let notices = Notices::default();
        let mut events = notices.subscribe();
        notices.event("a", "Warning", "EgressSkipped", "x".repeat(2000));
        let Ok(Notice::Platform(of)) = events.try_recv() else {
            panic!("a platform event");
        };
        assert_eq!(of.event.unwrap().message.chars().count(), TEXT_LIMIT);
    }
}
