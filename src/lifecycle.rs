// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The calls the driver sends to Substrate for a gateway request, by the
//! state of the actor. A transition that an earlier call left under way is
//! finished first: SuspendActor goes on with a SUSPENDING actor and
//! RevertActor with a REVERTING one (`workflow_suspend.go:172-179` and
//! `workflow_revert.go:154-158` under `cmd/ateapi/internal/controlapi` in
//! Substrate, at the commit in `substrate.rev`).

use crate::ateapi::ActorState;
use crate::registry::Target;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Call {
    Resume,
    Suspend,
    Revert,
}

/// A start ends with the actor RUNNING and its agents on the launch of the
/// start. The agents take a launch at their boot, and ResumeActor does nothing
/// on a RUNNING actor, so that one is suspended first. ResumeActor starts a
/// SUSPENDED actor and goes on with a RESUMING one. Substrate refuses it in
/// any other state, so a CRASHED actor goes back to its last snapshot first:
/// a resume that the driver did not start ends CRASHED, behind a record
/// that the gateway holds Stopped.
pub(crate) fn start(state: ActorState) -> &'static [Call] {
    match state {
        ActorState::Running | ActorState::Suspending => &[Call::Suspend, Call::Resume],
        ActorState::Crashed | ActorState::Reverting => &[Call::Revert, Call::Resume],
        ActorState::Unspecified
        | ActorState::Resuming
        | ActorState::Suspended
        | ActorState::Deleting => &[Call::Resume],
    }
}

/// What an explicit stop does after one read of its actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// The actor is stopped: no call.
    Confirm,
    /// This call ends the boot of the target.
    Call(Call),
    /// The read proves a boot that is not the one of the target: no call,
    /// and the launch of the target is over.
    Fence,
    /// The read does not say which boot the actor has: no call for now.
    Wait,
    /// The stop does not end what the read shows: no call.
    Refuse,
}

/// Both sides name an activation, and the two differ: `read` proves another
/// boot than the one of `of`. A side that names none proves nothing.
pub(crate) fn another_boot(of: Option<&str>, read: Option<&str>) -> bool {
    matches!((of, read), (Some(of), Some(read)) if of != read)
}

/// The step of an explicit stop with `target`, for a read that shows its
/// actor in `state` with the activation `names`, and the target that the
/// stop has from that step on. The target changes only with a call.
///
/// A stop ends with the actor SUSPENDED and its snapshot in durable storage.
/// SuspendActor goes to the activation of the target only, and a target
/// that names none takes the activation of the first RUNNING or SUSPENDING
/// read. A CRASHED actor cannot be checkpointed. RevertActor puts it back
/// at its last snapshot instead, which is the gateway's Error, Stop, Start
/// recovery. A stop that reverts suspends nothing later: the answer of its
/// revert can be lost, and the actor can run again after it. Substrate
/// refuses SuspendActor and RevertActor on a RESUMING actor, so a stop of
/// one fails. A resume whose call ended with no result leaves the actor
/// RESUMING, and only a start goes on with it.
pub(crate) fn stop(target: &Target, state: ActorState, names: Option<&str>) -> (Target, Step) {
    let of_target = target.activation();
    let same = |step| (target.clone(), step);
    if another_boot(of_target, names) {
        return same(Step::Fence);
    }
    let reverts = |seen: Option<&str>| Target::Revert(of_target.or(seen).map(str::to_string));
    match (state, target) {
        (ActorState::Suspended, _) => same(Step::Confirm),
        (ActorState::Crashed, _) => (reverts(None), Step::Call(Call::Revert)),
        // The revert of this stop began with no activation.
        (ActorState::Reverting, Target::Revert(None)) if names.is_some() => same(Step::Refuse),
        (ActorState::Reverting, _) => (reverts(names), Step::Call(Call::Revert)),
        (ActorState::Running | ActorState::Suspending, Target::Revert(_)) => same(Step::Refuse),
        (ActorState::Running | ActorState::Suspending, _) => match names {
            Some(names) => (Target::Boot(names.to_string()), Step::Call(Call::Suspend)),
            None => same(Step::Wait),
        },
        (ActorState::Unspecified | ActorState::Resuming | ActorState::Deleting, _) => {
            same(Step::Refuse)
        }
    }
}

/// Substrate refuses the call of a stop of an actor in `state`, and does
/// not change the actor before it does. SuspendActor returns a SUSPENDED
/// actor as it is, and its `ensureMarkedSuspending` then refuses every
/// state but RUNNING and SUSPENDING (`workflow_suspend.go:114-116` and
/// `172-175`). A CRASHED or a REVERTING actor gets RevertActor.
pub(crate) fn stop_is_refused(state: ActorState) -> bool {
    match state {
        ActorState::Running
        | ActorState::Suspending
        | ActorState::Suspended
        | ActorState::Crashed
        | ActorState::Reverting => false,
        ActorState::Unspecified | ActorState::Resuming | ActorState::Deleting => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_ends_with_a_resume_and_substrate_refuses_a_stop_in_three_states() {
        let states = [
            ActorState::Unspecified,
            ActorState::Resuming,
            ActorState::Running,
            ActorState::Suspending,
            ActorState::Suspended,
            ActorState::Crashed,
            ActorState::Deleting,
            ActorState::Reverting,
        ];
        let refused: Vec<_> = states.iter().filter(|s| stop_is_refused(**s)).collect();
        assert_eq!(
            refused,
            [
                &ActorState::Unspecified,
                &ActorState::Resuming,
                &ActorState::Deleting
            ]
        );
        for state in states {
            assert_eq!(start(state).last(), Some(&Call::Resume), "{state:?}");
        }
        assert_eq!(start(ActorState::Running), [Call::Suspend, Call::Resume]);
        assert_eq!(start(ActorState::Suspending), [Call::Suspend, Call::Resume]);
        assert_eq!(start(ActorState::Crashed), [Call::Revert, Call::Resume]);
        assert_eq!(start(ActorState::Reverting), [Call::Revert, Call::Resume]);
    }

    #[test]
    fn an_explicit_stop_sends_a_call_only_to_the_boot_of_its_target() {
        use ActorState::{
            Crashed, Deleting, Resuming, Reverting, Running, Suspended, Suspending, Unspecified,
        };
        let boot = |a: &str| Target::Boot(a.to_string());
        let revert = |a: Option<&str>| Target::Revert(a.map(str::to_string));
        let (suspend, call_revert) = (Step::Call(Call::Suspend), Step::Call(Call::Revert));
        // The target, the state and the activation of the read, then the
        // target after the step, and the step.
        let rows = [
            // The read proves another boot, in each state and on each path.
            (boot("a"), Running, Some("b"), boot("a"), Step::Fence),
            (boot("a"), Suspending, Some("b"), boot("a"), Step::Fence),
            (boot("a"), Reverting, Some("b"), boot("a"), Step::Fence),
            (boot("a"), Deleting, Some("b"), boot("a"), Step::Fence),
            (
                revert(Some("a")),
                Running,
                Some("b"),
                revert(Some("a")),
                Step::Fence,
            ),
            (
                revert(Some("a")),
                Reverting,
                Some("b"),
                revert(Some("a")),
                Step::Fence,
            ),
            // A suspended actor is stopped.
            (
                Target::Unpinned,
                Suspended,
                None,
                Target::Unpinned,
                Step::Confirm,
            ),
            (boot("a"), Suspended, None, boot("a"), Step::Confirm),
            (revert(None), Suspended, None, revert(None), Step::Confirm),
            // The revert keeps the activation that the stop had, or takes
            // the one that the first REVERTING read names.
            (Target::Unpinned, Crashed, None, revert(None), call_revert),
            (boot("a"), Crashed, None, revert(Some("a")), call_revert),
            (revert(None), Crashed, None, revert(None), call_revert),
            (
                Target::Unpinned,
                Reverting,
                Some("b"),
                revert(Some("b")),
                call_revert,
            ),
            (Target::Unpinned, Reverting, None, revert(None), call_revert),
            (
                boot("a"),
                Reverting,
                Some("a"),
                revert(Some("a")),
                call_revert,
            ),
            (boot("a"), Reverting, None, revert(Some("a")), call_revert),
            (
                revert(Some("a")),
                Reverting,
                Some("a"),
                revert(Some("a")),
                call_revert,
            ),
            (revert(None), Reverting, None, revert(None), call_revert),
            // A revert that began with no activation ends no boot that a
            // later read names.
            (
                revert(None),
                Reverting,
                Some("b"),
                revert(None),
                Step::Refuse,
            ),
            // A stop that reverts suspends nothing.
            (revert(None), Running, Some("b"), revert(None), Step::Refuse),
            (
                revert(Some("a")),
                Running,
                Some("a"),
                revert(Some("a")),
                Step::Refuse,
            ),
            (
                revert(Some("a")),
                Suspending,
                None,
                revert(Some("a")),
                Step::Refuse,
            ),
            // The pin, and the suspend of the boot of the target.
            (Target::Unpinned, Running, Some("b"), boot("b"), suspend),
            (Target::Unpinned, Suspending, Some("b"), boot("b"), suspend),
            (boot("a"), Running, Some("a"), boot("a"), suspend),
            (boot("a"), Suspending, Some("a"), boot("a"), suspend),
            // A read that names no activation does not say which boot runs.
            (
                Target::Unpinned,
                Running,
                None,
                Target::Unpinned,
                Step::Wait,
            ),
            (boot("a"), Running, None, boot("a"), Step::Wait),
            (boot("a"), Suspending, None, boot("a"), Step::Wait),
            // Substrate stops no actor in these states.
            (boot("a"), Resuming, None, boot("a"), Step::Refuse),
            (
                Target::Unpinned,
                Deleting,
                Some("b"),
                Target::Unpinned,
                Step::Refuse,
            ),
            (revert(None), Unspecified, None, revert(None), Step::Refuse),
        ];
        for (target, state, names, after, step) in rows {
            let stopped = stop(&target, state, names);
            assert_eq!(stopped, (after, step), "{target:?} {state:?} {names:?}");
            // A stop is one call at most, and no resume.
            assert_ne!(stopped.1, Step::Call(Call::Resume));
        }
        for state in [Running, Suspending, Crashed, Reverting, Suspended] {
            assert!(!stop_is_refused(state), "{state:?}");
        }

        assert!(another_boot(Some("a"), Some("b")));
        for (of, read) in [
            (Some("a"), Some("a")),
            (Some("a"), None),
            (None, Some("b")),
            (None, None),
        ] {
            assert!(!another_boot(of, read), "{of:?} {read:?}");
        }
    }
}
