// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The watcher of a boot: an instance that failed is the failure of the
//! sandbox, and the driver then owes a suspend of the boot.

use std::sync::Arc;
use std::time::Duration;

use openshell_supervisor_control::InstanceSupervision;
use tonic::Code;

use crate::ateapi::{self, ActorState};
use crate::launches::{Launches, activation, uid_and_state};
use crate::lifecycle::another_boot;
use crate::registry::{ExplicitStop, Failed, LaunchState, Launched, Owed, Target, View};
use crate::supervision::{Gone, gone};

/// The time between two readings of the instance of a boot.
pub(crate) const VERDICT_POLL: Duration = Duration::from_secs(1);
/// An instance that no member hosts for this long does not come back.
const ABSENT_LIMIT: Duration = Duration::from_secs(30);

/// The reason of the platform event for an instance that failed.
const VERDICT_REASON: &str = "SupervisorFailed";
/// The reason of the platform event for an instance that exited.
const EXITED_REASON: &str = "InstanceExited";
pub(crate) const NOT_HOSTED: &str = "the supervisor pool does not host the sandbox";

/// The wait after the first try of a suspend that the driver owes. It
/// doubles after each try, to `REPAIR_LIMIT` at most.
const REPAIR_WAIT: Duration = Duration::from_secs(1);
const REPAIR_LIMIT: Duration = Duration::from_secs(60);

/// What the watcher of a boot does at a poll.
enum Poll {
    Read,
    /// A stop of the boot is under way.
    Wait,
    /// The boot is over, or its failure is known.
    End,
}

/// What the watcher of a boot does after its readings gave a verdict.
enum Settled {
    /// The watcher ends.
    End,
    /// The readings count no more: the next one is the first again.
    Reset,
    /// The driver did not keep the verdict: the next reading that gives it
    /// writes it again.
    Keep,
}

/// The cause in `view` that the driver owes a suspend for.
pub(crate) fn owed(view: &View) -> Option<&Failed> {
    let failed = view.failed.as_ref();
    failed.filter(|failed| failed.owes == Some(Owed::Suspend) && failed.activation.is_some())
}

/// The suspend that the driver owes for `debt` can go: the launch of
/// `view` is the one of the cause, and a pending stop has the boot of the
/// cause as its target.
fn due(view: &View, debt: &Failed) -> bool {
    let launch = view.launch.as_ref();
    let own = launch.is_some_and(|launch| {
        launch.actor_uid == debt.actor_uid
            && launch.route == debt.route
            && launch.generation == debt.generation
    });
    let pending = view.stop.as_ref().filter(|stop| !stop.confirmed);
    let aimed = pending.is_none_or(|stop| match &stop.target {
        Target::Boot(boot) => Some(boot) == debt.activation.as_ref(),
        Target::Unpinned | Target::Revert(_) => false,
    });
    own && aimed
}

/// What a read of the actor says for the suspend that the driver owes.
enum Try {
    /// The actor is suspended or the boot is over, and why: no call.
    Paid(&'static str),
    /// SuspendActor with this version.
    Send(i64),
    /// The read proves nothing: no call.
    Stays,
}

/// `Try` for `debt` and `read`, a read of the actor. Nothing for a name
/// with no actor.
fn tried(debt: &Failed, read: Option<&ateapi::Actor>) -> Try {
    let Some(read) = read else {
        return Try::Paid("the actor is gone");
    };
    let (uid, state) = uid_and_state(read);
    let version = read.metadata.as_ref().map_or(0, |m| m.version);
    let names = activation(read);
    match state {
        _ if uid.is_empty() => Try::Stays,
        _ if uid != debt.actor_uid => Try::Paid("the name has a later actor"),
        ActorState::Suspended => Try::Paid("the actor is suspended"),
        ActorState::Crashed => Try::Paid("the actor crashed"),
        _ if another_boot(debt.activation.as_deref(), names) => {
            Try::Paid("the actor runs another boot")
        }
        ActorState::Running | ActorState::Suspending if names.is_some() && version > 0 => {
            Try::Send(version)
        }
        _ => Try::Stays,
    }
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

    /// One reading of the instance of `sandbox` under `route`.
    fn gone(&self, route: &str, sandbox: &str) -> Gone {
        match self.supervision.supervision(route, sandbox) {
            InstanceSupervision::Unavailable => {
                gone(&self.supervision.controller().observed(route), sandbox)
            }
            _ => Gone::Unknown,
        }
    }

    /// Reads the instance of a boot until the boot is over. An instance
    /// that failed, in two readings, or that no member hosts for
    /// `ABSENT_LIMIT`, is the failure of the sandbox (`fail`). An instance
    /// that exited, in two readings, is none (`exited`). No reading counts
    /// while a stop of the boot is under way.
    pub(crate) async fn watch(
        self: Arc<Self>,
        actor: String,
        route: String,
        sandbox: String,
        generation: String,
    ) {
        let mut ended: Option<Gone> = None;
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
            let gone = self.gone(&route, &sandbox);
            let settled = match &gone {
                Gone::Ended(_) | Gone::Exited(_) => {
                    absent = None;
                    let again = ended.as_ref() == Some(&gone);
                    ended = Some(gone.clone());
                    again
                }
                Gone::Absent => {
                    ended = None;
                    let since = *absent.get_or_insert_with(tokio::time::Instant::now);
                    since.elapsed() >= ABSENT_LIMIT
                }
                Gone::Unknown => {
                    (ended, absent) = (None, None);
                    false
                }
            };
            if !settled {
                continue;
            }
            let settled = self.settle(&actor, &route, &sandbox, &generation, &gone);
            match settled.await {
                Settled::End => return,
                Settled::Reset => (ended, absent) = (None, None),
                Settled::Keep => {}
            }
        }
    }

    /// The readings of the watcher of a boot gave `gone`. With the turn of
    /// the actor, one more reading gives it still: the failure of the
    /// sandbox, or the event of an instance that exited. The readings from
    /// before the wait for the turn count no more when that reading
    /// differs, and when a stop of the boot is under way.
    async fn settle(
        self: &Arc<Self>,
        actor: &str,
        route: &str,
        sandbox: &str,
        generation: &str,
        gone: &Gone,
    ) -> Settled {
        let turn = self.turn(actor).await;
        if self.gone(route, sandbox) != *gone {
            return Settled::Reset;
        }
        let text = match gone {
            Gone::Ended(text) => text,
            Gone::Absent => NOT_HOSTED,
            Gone::Exited(exit_code) => return self.exited(actor, route, generation, *exit_code),
            Gone::Unknown => return Settled::Reset,
        };
        let failed = match self.fail(actor, route, generation, text) {
            Ok(failed) => failed,
            Err(err) => {
                tracing::warn!(actor, %err, "the driver did not keep the verdict of the supervisor");
                return Settled::Keep;
            }
        };
        let Some(failed) = failed else {
            // A stop that fails while the actor runs makes the launch live
            // again. A later boot, or a boot that is over, has no verdict.
            return match self.watched(actor, route, generation) {
                Poll::Wait => Settled::Reset,
                Poll::Read | Poll::End => Settled::End,
            };
        };
        tracing::warn!(sandbox = %actor, route = %route, text = %text, "supervisor verdict");
        self.withdraw(route, "the instance of the boot failed");
        self.notices
            .event(actor, "Warning", VERDICT_REASON, text.to_string());
        if failed.owes.is_some() && !self.suspend_owed(actor, &failed).await {
            drop(turn);
            tokio::spawn(self.clone().repair(actor.to_string(), failed));
        }
        Settled::End
    }

    /// The instance of the boot exited with `exit_code`, and the launch of
    /// the boot is `launched`: a log line and one event. No record changes.
    fn exited(&self, actor: &str, route: &str, generation: &str, exit_code: i32) -> Settled {
        match self.watched(actor, route, generation) {
            Poll::Read => {
                tracing::info!(sandbox = %actor, route = %route, exit_code, "the instance exited");
                let text = format!("the sandbox instance ended with exit code {exit_code}");
                self.notices.event(actor, "Normal", EXITED_REASON, text);
                Settled::End
            }
            Poll::Wait => Settled::Reset,
            Poll::End => Settled::End,
        }
    }

    /// The instance of the boot failed with `text`, and the launch of the
    /// boot is `launched`: one write ends the boot and keeps the cause of
    /// the sandbox, in the place of one that a later start superseded, of
    /// one of another actor and of one that a stop acknowledged. That
    /// confirmed stop goes, and a pending one stays. The driver owes a
    /// suspend for a boot whose launch names its activation. The cause,
    /// and nothing for another launch.
    fn fail(
        &self,
        actor: &str,
        route: &str,
        generation: &str,
        text: &str,
    ) -> std::io::Result<Option<Failed>> {
        let failed = self.registry.change(actor, |view| {
            let launch = view.launch.as_ref()?;
            let watched = launch.route == route
                && launch.generation == generation
                && launch.state == LaunchState::Launched
                && view.cause(&launch.actor_uid).is_none();
            let acknowledges =
                |stop: &ExplicitStop| stop.confirmed && stop.actor_uid == launch.actor_uid;
            watched.then(|| View {
                launch: Some(Launched {
                    state: LaunchState::Retired,
                    ..launch.clone()
                }),
                failed: Some(Failed {
                    owes: launch.activation_uid.as_ref().map(|_| Owed::Suspend),
                    ..Failed::of(launch, text.to_string())
                }),
                stop: view.stop.clone().filter(|stop| !acknowledges(stop)),
                ..view.clone()
            })
        })?;
        Ok(failed.and_then(|view| view.failed))
    }

    /// The suspend that the driver owes for `debt`, the cause of a failed
    /// boot of `actor`, until the entry has no such debt: a try with the
    /// turn of the actor (`suspend_owed`) after each wait.
    pub(crate) async fn repair(self: Arc<Self>, actor: String, debt: Failed) {
        let mut wait = REPAIR_WAIT;
        loop {
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(REPAIR_LIMIT);
            let _turn = self.turn(&actor).await;
            if self.suspend_owed(&actor, &debt).await {
                return;
            }
        }
    }

    /// One try of the suspend that the driver owes for `debt`, the cause
    /// of a failed boot of `actor` (`owed`). The caller has the turn of the
    /// actor. A call follows a fresh read, when the debt is due (`due`),
    /// and names the uid and the version of that read. After ABORTED the
    /// try reads and sends one more time. True when the entry has no such
    /// debt after it.
    async fn suspend_owed(&self, actor: &str, debt: &Failed) -> bool {
        let object = ateapi::ObjectRef {
            atespace: self.control.atespace.clone(),
            name: actor.to_string(),
        };
        for _ in 0..2 {
            let view = self.registry.view(actor).unwrap_or_default();
            if owed(&view) != Some(debt) {
                return true;
            }
            if !due(&view, debt) {
                return false;
            }
            let get = ateapi::GetActorRequest {
                actor: Some(object.clone()),
            };
            let read = match self.control.client.get_actor(get).await {
                Ok(read) => Some(read),
                Err(status) if status.code() == Code::NotFound => None,
                Err(status) => {
                    tracing::warn!(actor, %status, "no read for the suspend of a failed boot");
                    return false;
                }
            };
            let version = match tried(debt, read.as_ref()) {
                Try::Paid(why) => return self.paid(actor, debt, why),
                Try::Stays => return false,
                Try::Send(version) => version,
            };
            let suspend = ateapi::SuspendActorRequest {
                actor: Some(object.clone()),
                options: Some(ateapi::SuspendOptions {
                    mode: ateapi::DurabilityMode::Synchronous as i32,
                    version,
                    uid: debt.actor_uid.clone(),
                }),
            };
            match self.control.client.suspend_actor(suspend).await {
                Ok(()) => return self.paid(actor, debt, "the driver suspended the actor"),
                Err(status) if status.code() == Code::Aborted => {}
                Err(status) => {
                    tracing::warn!(actor, %status, "the suspend of a failed boot failed");
                    return false;
                }
            }
        }
        false
    }

    /// The driver owes no suspend for `debt` any more, and `why`. False
    /// after a write that failed.
    fn paid(&self, actor: &str, debt: &Failed, why: &str) -> bool {
        let paid = self.registry.change(actor, |view| {
            let failed = view.failed.as_ref().filter(|failed| *failed == debt)?;
            Some(View {
                failed: Some(Failed {
                    owes: None,
                    ..failed.clone()
                }),
                ..view.clone()
            })
        });
        match paid {
            Ok(_) => {
                tracing::info!(actor, why, "the driver owes no suspend for the failed boot");
                true
            }
            Err(err) => {
                tracing::warn!(actor, %err, "the driver did not keep the end of a debt");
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
            // The boot is over, and the launch names no boot of Substrate:
            // the driver owes no call.
            assert_eq!(pooled.state("s1"), LaunchState::Retired);
            assert!(pooled.withdrawn(&launch.route));
            assert_eq!(
                pooled.registry.view("s1").unwrap().failed.unwrap().owes,
                None
            );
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
    async fn an_instance_that_exited_is_no_failure_of_the_sandbox_and_gives_one_event() {
        for exit_code in [0, 3] {
            let pooled = pooled();
            let mut notices = pooled.notices.subscribe();
            let launch = pooled.launched("s1").await;
            pooled.report(&launch, SandboxInstancePhaseReport::Exited { exit_code });
            tokio::time::sleep(VERDICT_POLL * 3).await;
            let Ok(Notice::Platform(of)) = notices.try_recv() else {
                panic!("a platform event");
            };
            let event = of.event.unwrap();
            let text = format!("the sandbox instance ended with exit code {exit_code}");
            assert_eq!(
                [&of.sandbox_id, &event.r#type, &event.reason, &event.message],
                ["s1", "Normal", EXITED_REASON, &text]
            );
            // No record changes, and the pool keeps the instance.
            assert_eq!(pooled.registry.launch("s1"), Some(launch.clone()));
            assert_eq!(pooled.failure("s1"), None);
            assert!(!pooled.withdrawn(&launch.route));
            // One time: the watcher of the boot ended.
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert!(notices.try_recv().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_reading_that_changes_while_the_watcher_waits_for_the_turn_is_no_verdict() {
        let failed = || SandboxInstancePhaseReport::Failed {
            error: "ended".to_string(),
        };
        let pooled = pooled();
        let mut notices = pooled.notices.subscribe();
        let launch = pooled.launched("s1").await;
        // A call of the actor has its turn while the instance exits, and
        // the instance fails before the call ends.
        let turn = pooled.launches.turn("s1").await;
        pooled.report(&launch, SandboxInstancePhaseReport::Exited { exit_code: 0 });
        tokio::time::sleep(VERDICT_POLL * 3).await;
        pooled.report(&launch, failed());
        drop(turn);
        tokio::time::sleep(VERDICT_POLL / 2).await;
        assert!(notices.try_recv().is_err());
        // The watcher goes on: the failure of the sandbox.
        tokio::time::sleep(VERDICT_POLL * 2).await;
        assert_eq!(pooled.failure("s1"), Some(SUPERVISOR_FAILED.to_string()));

        // The instance fails, and supervises again before the call ends.
        let launch = pooled.launched("s2").await;
        let turn = pooled.launches.turn("s2").await;
        pooled.report(&launch, failed());
        tokio::time::sleep(VERDICT_POLL * 3).await;
        pooled.report(&launch, SandboxInstancePhaseReport::Supervising);
        drop(turn);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.failure("s2"), None);
        assert_eq!(pooled.registry.launch("s2"), Some(launch));
    }

    #[tokio::test(start_paused = true)]
    async fn a_reading_from_before_a_wait_for_the_turn_is_not_the_first_of_two() {
        let failed = || SandboxInstancePhaseReport::Failed {
            error: "ended".to_string(),
        };
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        // The watcher reads the failure two times and waits for the turn.
        // The instance supervises again before the call ends.
        let turn = pooled.launches.turn("s1").await;
        pooled.report(&launch, failed());
        tokio::time::sleep(VERDICT_POLL * 3).await;
        pooled.report(&launch, SandboxInstancePhaseReport::Supervising);
        drop(turn);
        tokio::time::sleep(VERDICT_POLL / 2).await;
        // One reading of a failure after that is no verdict.
        pooled.report(&launch, failed());
        tokio::time::sleep(VERDICT_POLL).await;
        pooled.report(&launch, SandboxInstancePhaseReport::Supervising);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.failure("s1"), None);
        assert_eq!(pooled.registry.launch("s1"), Some(launch));
    }

    #[tokio::test(start_paused = true)]
    async fn a_verdict_that_waits_for_the_turn_of_a_stop_fails_no_boot_that_stops() {
        let pooled = pooled();
        let mut notices = pooled.notices.subscribe();
        let launch = pooled.launched("s1").await;
        // A stop has the turn of the actor. The instance fails before the
        // stop makes the launch `stopping`.
        let turn = pooled.launches.turn("s1").await;
        let failed = SandboxInstancePhaseReport::Failed {
            error: "ended".to_string(),
        };
        pooled.report(&launch, failed);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        let stop = pooled.launches.stop("s1", "u1");
        drop(turn);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.failure("s1"), None);
        assert_eq!(pooled.state("s1"), LaunchState::Stopping);
        assert!(!pooled.withdrawn(&launch.route));
        assert!(notices.try_recv().is_err());

        // The stop fails while the actor runs its boot: the launch is live
        // again, and its watcher reads the instance still.
        let stopping = [LaunchState::Stopping];
        let live =
            pooled
                .registry
                .move_launch("s1", &launch.route, &stopping, LaunchState::Launched);
        live.unwrap().unwrap();
        drop(stop);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        assert_eq!(pooled.failure("s1"), Some(SUPERVISOR_FAILED.to_string()));
        assert_eq!(pooled.state("s1"), LaunchState::Retired);
    }

    #[tokio::test(start_paused = true)]
    async fn a_verdict_ends_the_confirmed_stop_of_the_actor() {
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let confirmed = |view: &View| {
            Some(View {
                stop: Some(ExplicitStop {
                    actor_uid: "u1".to_string(),
                    target: Target::Unpinned,
                    confirmed: true,
                }),
                ..view.clone()
            })
        };
        pooled.registry.change("s1", confirmed).unwrap().unwrap();
        let failed = SandboxInstancePhaseReport::Failed {
            error: "ended".to_string(),
        };
        pooled.report(&launch, failed);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        // No stop acknowledges the cause of the boot.
        assert_eq!(pooled.registry.view("s1").unwrap().stop, None);
        assert_eq!(pooled.failure("s1"), Some(SUPERVISOR_FAILED.to_string()));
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
