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
/// start. The agents take a launch at a wakeup, and ResumeActor does nothing
/// on a RUNNING actor, so that one is suspended first. ResumeActor starts a
/// SUSPENDED actor and goes on with a RESUMING one. Substrate refuses it in
/// any other state.
pub(crate) fn start(state: ActorState) -> &'static [Call] {
    match state {
        ActorState::Running | ActorState::Suspending => &[Call::Suspend, Call::Resume],
        ActorState::Reverting => &[Call::Revert, Call::Resume],
        _ => &[Call::Resume],
    }
}

/// A stop ends with the actor SUSPENDED and its snapshot in durable storage.
/// A CRASHED actor cannot be checkpointed. RevertActor puts it back at its
/// last snapshot instead, which is the gateway's Error, Stop, Start recovery.
/// Substrate refuses SuspendActor on a RESUMING actor: the stop mark stands,
/// and the actor is suspended when it runs (`hold`).
pub(crate) fn stop(state: ActorState) -> &'static [Call] {
    match state {
        ActorState::Crashed | ActorState::Reverting => &[Call::Revert],
        _ => &[Call::Suspend],
    }
}

/// Substrate resumed an actor that the gateway stopped: an operator, or a
/// request through the router. The gateway's stop stands.
pub(crate) fn hold(state: ActorState, stopped: bool) -> &'static [Call] {
    if stopped && state == ActorState::Running {
        &[Call::Suspend]
    } else {
        &[]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_state_has_one_last_call_and_only_a_stopped_running_actor_is_held() {
        let states: Vec<ActorState> = (0..).map_while(|i| ActorState::try_from(i).ok()).collect();
        assert!(states.contains(&ActorState::Deleting), "{states:?}");
        for state in states {
            assert_eq!(start(state).last(), Some(&Call::Resume), "{state:?}");
            assert!(!stop(state).contains(&Call::Resume), "{state:?}");
            assert_eq!(stop(state).len(), 1, "{state:?}");
            assert!(hold(state, false).is_empty(), "{state:?}");
            let held = hold(state, true) == [Call::Suspend];
            assert_eq!(held, state == ActorState::Running, "{state:?}");
        }
        assert_eq!(start(ActorState::Running), [Call::Suspend, Call::Resume]);
        assert_eq!(start(ActorState::Suspending), [Call::Suspend, Call::Resume]);
        assert_eq!(start(ActorState::Reverting), [Call::Revert, Call::Resume]);
        assert_eq!(stop(ActorState::Crashed), [Call::Revert]);
        assert_eq!(stop(ActorState::Reverting), [Call::Revert]);
    }
}
