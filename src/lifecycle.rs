// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The calls the driver sends to Substrate for a gateway request, by the
//! state of the actor. A transition that an earlier call left under way is
//! finished first: SuspendActor goes on with a SUSPENDING actor and
//! RevertActor with a REVERTING one (`workflow_suspend.go:172-179` and
//! `workflow_revert.go:154-158` under `cmd/ateapi/internal/controlapi` in
//! Substrate, at the commit in `substrate.rev`).

use crate::ateapi::ActorState;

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

/// A stop ends with the actor SUSPENDED and its snapshot in durable storage.
/// A CRASHED actor cannot be checkpointed. RevertActor puts it back at its
/// last snapshot instead, which is the gateway's Error, Stop, Start recovery.
/// Substrate refuses SuspendActor and RevertActor on a RESUMING actor, so a
/// stop of one fails. A resume whose call ended with no result leaves the
/// actor RESUMING, and only a start goes on with it.
pub(crate) fn stop(state: ActorState) -> &'static [Call] {
    match state {
        ActorState::Crashed | ActorState::Reverting => &[Call::Revert],
        ActorState::Unspecified
        | ActorState::Resuming
        | ActorState::Running
        | ActorState::Suspending
        | ActorState::Suspended
        | ActorState::Deleting => &[Call::Suspend],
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
    fn a_start_ends_with_a_resume_and_a_stop_is_one_call_that_is_no_resume() {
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
            assert!(!stop(state).contains(&Call::Resume), "{state:?}");
            assert_eq!(stop(state).len(), 1, "{state:?}");
        }
        assert_eq!(start(ActorState::Running), [Call::Suspend, Call::Resume]);
        assert_eq!(start(ActorState::Suspending), [Call::Suspend, Call::Resume]);
        assert_eq!(start(ActorState::Crashed), [Call::Revert, Call::Resume]);
        assert_eq!(start(ActorState::Reverting), [Call::Revert, Call::Resume]);
        assert_eq!(stop(ActorState::Crashed), [Call::Revert]);
        assert_eq!(stop(ActorState::Reverting), [Call::Revert]);
    }
}
