// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The watcher of a boot: an instance that ended is the failure of the sandbox.

use std::sync::Arc;
use std::time::Duration;

use openshell_supervisor_control::InstanceSupervision;

use crate::launches::Launches;
use crate::registry::{Failed, LaunchState, View};
use crate::supervision::{Gone, gone};

/// The time between two readings of the instance of a boot.
pub(crate) const VERDICT_POLL: Duration = Duration::from_secs(1);
/// An instance that no member hosts for this long does not come back.
const ABSENT_LIMIT: Duration = Duration::from_secs(30);

/// The reason of the platform event for an instance that failed.
const VERDICT_REASON: &str = "SupervisorFailed";
pub(crate) const NOT_HOSTED: &str = "the supervisor pool does not host the sandbox";

/// What the watcher of a boot does at a poll.
enum Poll {
    Read,
    /// A stop of the boot is under way.
    Wait,
    /// The boot is over, or its failure is known.
    End,
}

impl Launches {
    /// What the watcher of the boot of `route` does now, by the launch of
    /// the current boot of the actor and the cause of its sandbox.
    fn watched(&self, actor: &str, route: &str, generation: &str) -> Poll {
        let view = self.registry.view(actor).unwrap_or_default();
        let launch = view.launch.as_ref().filter(|launch| {
            launch.route == route
                && launch.generation == generation
                && view.cause(&launch.actor_uid).is_none()
        });
        match launch.map(|launch| launch.state) {
            Some(LaunchState::Launched) => Poll::Read,
            // A stop that fails while the actor runs makes the launch live
            // again.
            Some(LaunchState::Stopping) => Poll::Wait,
            _ => Poll::End,
        }
    }

    /// Reads the instance of a boot until the boot is over. An instance
    /// that ended, in two readings, or that no member hosts for
    /// `ABSENT_LIMIT`, is the failure of the sandbox. No reading counts
    /// while a stop of the boot is under way.
    pub(crate) async fn watch(
        self: Arc<Self>,
        actor: String,
        route: String,
        sandbox: String,
        generation: String,
    ) {
        let mut ended: Option<String> = None;
        let mut absent: Option<tokio::time::Instant> = None;
        loop {
            tokio::time::sleep(VERDICT_POLL).await;
            match self.watched(&actor, &route, &generation) {
                Poll::Read => {}
                Poll::Wait => {
                    (ended, absent) = (None, None);
                    continue;
                }
                Poll::End => return,
            }
            let supervision = self.supervision.supervision(&route, &sandbox);
            let gone = match supervision {
                InstanceSupervision::Unavailable => {
                    gone(&self.supervision.controller().observed(&route), &sandbox)
                }
                _ => Gone::Unknown,
            };
            let verdict = match gone {
                Gone::Ended(text) => {
                    absent = None;
                    let again = ended.as_deref() == Some(text.as_str());
                    ended = Some(text.clone());
                    again.then_some(text)
                }
                Gone::Absent => {
                    ended = None;
                    let since = *absent.get_or_insert_with(tokio::time::Instant::now);
                    (since.elapsed() >= ABSENT_LIMIT).then(|| NOT_HOSTED.to_string())
                }
                Gone::Unknown => {
                    (ended, absent) = (None, None);
                    None
                }
            };
            if verdict.is_some_and(|text| self.fail(&actor, &route, &generation, &text)) {
                return;
            }
        }
    }

    /// The instance of the boot failed with `text`: the cause of the
    /// sandbox, in the place of one that a later start superseded and of
    /// one of another actor. False when the driver did not keep it.
    fn fail(&self, actor: &str, route: &str, generation: &str, text: &str) -> bool {
        let failed = self.registry.change(actor, |view| {
            let launch = view.launch.as_ref()?;
            let watched = launch.route == route
                && launch.generation == generation
                && launch.state == LaunchState::Launched
                && view.cause(&launch.actor_uid).is_none();
            watched.then(|| View {
                failed: Some(Failed::of(launch, text.to_string())),
                ..view.clone()
            })
        });
        match failed {
            Ok(Some(_)) => {
                tracing::warn!(sandbox = %actor, route = %route, text = %text, "supervisor verdict");
                self.notices
                    .event(actor, "Warning", VERDICT_REASON, text.to_string());
                true
            }
            // A later boot or a stop: the verdict is of no sandbox.
            Ok(None) => true,
            Err(err) => {
                tracing::warn!(actor, %err, "the driver did not keep the verdict of the supervisor");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use openshell_core::driver_utils::WORKSPACE_VALIDATION_FAILED_MESSAGE;
    use openshell_supervisor_control::SandboxInstancePhaseReport;

    use super::*;
    use crate::launches::tests::pooled;
    use crate::supervision::SUPERVISOR_FAILED;
    use crate::watch::Notice;

    #[tokio::test(start_paused = true)]
    async fn an_instance_that_ended_is_the_failure_of_the_sandbox_with_a_fixed_text() {
        let failed = |error: &str| SandboxInstancePhaseReport::Failed {
            error: error.to_string(),
        };
        for (phase, text) in [
            (
                failed("image workspace validation failed: /srv is the token abc"),
                WORKSPACE_VALIDATION_FAILED_MESSAGE.to_string(),
            ),
            (failed("the token abc"), SUPERVISOR_FAILED.to_string()),
            (
                SandboxInstancePhaseReport::Exited { exit_code: 3 },
                "the sandbox instance ended with exit code 3".to_string(),
            ),
        ] {
            let pooled = pooled();
            let mut notices = pooled.notices.subscribe();
            let launch = pooled.launched("s1").await;
            pooled.report(&launch, SandboxInstancePhaseReport::Supervising);
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert_eq!(pooled.failure("s1"), None);

            pooled.report(&launch, phase);
            tokio::time::sleep(VERDICT_POLL * 3).await;
            assert_eq!(pooled.failure("s1"), Some(text.clone()));
            assert_eq!(pooled.state("s1"), LaunchState::Launched);
            let Ok(Notice::Platform(of)) = notices.try_recv() else {
                panic!("a platform event");
            };
            let event = of.event.unwrap();
            assert_eq!(
                [&of.sandbox_id, &event.r#type, &event.reason, &event.message],
                ["s1", "Warning", VERDICT_REASON, &text]
            );
            // One time: the watcher of the boot ended.
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert!(notices.try_recv().is_err());
            // The cause shows until the next launch.
            pooled.launches.stop("s1", "u1").stopped("stop");
            assert_eq!(pooled.failure("s1"), Some(text));
            assert_eq!(pooled.state("s1"), LaunchState::Retired);
            pooled.launched("s1").await;
            assert_eq!(pooled.failure("s1"), None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_reading_of_an_end_and_a_short_absence_are_no_failure() {
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let failed = SandboxInstancePhaseReport::Failed {
            error: "a reading".to_string(),
        };
        // One poll reads the end, and the next one does not.
        pooled.report(&launch, failed);
        tokio::time::sleep(VERDICT_POLL * 3 / 2).await;
        pooled.report(&launch, SandboxInstancePhaseReport::Supervising);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.failure("s1"), None);

        // The pool does not host the instance.
        pooled.edit_view(|view| {
            view.expired.insert(launch.route.clone());
        });
        tokio::time::sleep(ABSENT_LIMIT - VERDICT_POLL).await;
        assert_eq!(pooled.failure("s1"), None);
        // It hosts the instance again, and then no more.
        pooled.edit_view(|view| {
            view.expired.remove(&launch.route);
        });
        tokio::time::sleep(VERDICT_POLL * 2).await;
        pooled.edit_view(|view| {
            view.expired.insert(launch.route.clone());
        });
        tokio::time::sleep(ABSENT_LIMIT - VERDICT_POLL).await;
        assert_eq!(pooled.failure("s1"), None);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        assert_eq!(pooled.failure("s1"), Some(NOT_HOSTED.to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_an_instance_is_no_failure_of_a_boot_that_stops_or_of_a_later_boot() {
        let failed = || SandboxInstancePhaseReport::Failed {
            error: "ended".to_string(),
        };
        // The stop of the sandbox began, and the instance ends.
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let stop = pooled.launches.stop("s1", "u1");
        assert_eq!(pooled.state("s1"), LaunchState::Stopping);
        pooled.report(&launch, failed());
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.failure("s1"), None);
        // The actor stopped.
        stop.stopped("stop");
        assert_eq!(pooled.state("s1"), LaunchState::Retired);
        assert!(pooled.withdrawn(&launch.route));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.failure("s1"), None);

        // The instance of the boot before the current one ends.
        let first = pooled.launched("s2").await;
        let second = pooled.launched("s2").await;
        pooled.report(&first, failed());
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.registry.launch("s2"), Some(second));
    }
}
