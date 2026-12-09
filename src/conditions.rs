// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The table from an actor's state to the conditions the gateway derives a
//! sandbox's phase from.

use std::collections::HashMap;

use openshell_core::proto::compute::v1::{DriverCondition, DriverSandbox, DriverSandboxStatus};

use crate::ateapi;
use crate::tickets::Tickets;

/// `Ready` reasons the gateway treats as transient. Any reason not on its
/// allowlist (`is_terminal_failure_reason` in openshell-server) turns a
/// `Ready=False` condition into a sticky `Error`.
const REASON_RUNNING: &str = "ContainerRunning";
const REASON_STARTING: &str = "ContainerStarting";

/// Project a Substrate `Actor` into the gateway-facing `DriverSandbox`
/// shape. The actor is named by the sandbox id; the gateway's own name for
/// it is in `names` when the driver recorded one, and the gateway takes the
/// name from every snapshot, so an actor with no recorded name shows under
/// its id. `spec` is `None`: the gateway already has the spec it gave us at
/// create time. `tickets` has what an agent of the actor reported since
/// the last start.
pub(crate) fn actor_to_driver_sandbox(
    actor: &ateapi::Actor,
    names: &HashMap<String, String>,
    tickets: &Tickets,
) -> DriverSandbox {
    let meta = actor.metadata.clone().unwrap_or_default();
    let failed = tickets.failed(&meta.name, &meta.uid);
    DriverSandbox {
        id: meta.name.clone(),
        name: names
            .get(&meta.name)
            .cloned()
            .unwrap_or_else(|| meta.name.clone()),
        namespace: meta.atespace.clone(),
        spec: None,
        status: Some(actor_to_driver_status(
            actor,
            failed.as_deref().unwrap_or_default(),
        )),
        workspace: meta.atespace,
    }
}

fn actor_to_driver_status(actor: &ateapi::Actor, failed: &str) -> DriverSandboxStatus {
    let name = actor
        .metadata
        .as_ref()
        .map(|m| m.name.clone())
        .unwrap_or_default();
    let status = actor.status.clone().unwrap_or_default();
    let state = status.state();
    let instance_id = status
        .worker_assignment
        .as_ref()
        .map(|w| w.worker_pod.clone())
        .unwrap_or_default();
    DriverSandboxStatus {
        name,
        instance_id,
        agent_fd: String::new(),
        sandbox_fd: String::new(),
        conditions: actor_state_conditions(
            state,
            !status.snapshots.is_empty(),
            status.crash.as_ref().map_or("", |c| c.message.as_str()),
            failed,
        ),
        deleting: state == ateapi::ActorState::Deleting,
        resolved_identity: None,
        fence_evidence: None,
    }
}

fn condition(r#type: &str, status: &str, reason: &str, message: &str) -> DriverCondition {
    DriverCondition {
        r#type: r#type.to_string(),
        status: status.to_string(),
        reason: reason.to_string(),
        message: message.to_string(),
        transition_time: None,
    }
}

/// Conditions the gateway derives `SandboxPhase` from. `Ready=True` is
/// Ready. `Suspended=True` without `Ready=True` is Stopped. `Ready=False`
/// is a sticky Error unless its reason is on the gateway's transient
/// allowlist, so in-flight states carry a transient reason or no `Ready`
/// condition at all. A crashed actor is a deliberate Error: it needs
/// `RevertActor`.
/// Its message carries `crash`, Substrate's reason, when there is one.
///
/// `failed` is the report of an agent: a container of the actor has no
/// child. The actor still runs, so Substrate's state does not show it. It
/// is an Error too, and the next start runs a new child. For a running
/// actor, the report of a supervisor that refused the working directory has
/// OpenShell's reason.
///
/// A suspended actor that has a snapshot is Stopped, whoever suspended it:
/// its next resume is a boot, and the agents get a launch from a start of
/// the gateway only. `snapshot` is false for an actor that never ran to a
/// suspend: after its create, and after the revert of a crash before its
/// first stop. That one waits for a start.
fn actor_state_conditions(
    state: ateapi::ActorState,
    snapshot: bool,
    crash: &str,
    failed: &str,
) -> Vec<DriverCondition> {
    use ateapi::ActorState::{
        Crashed, Deleting, Resuming, Reverting, Running, Suspended, Suspending, Unspecified,
    };
    use openshell_core::driver_utils::{
        CONDITION_EXITED, CONDITION_STOPPED, CONDITION_WORKSPACE_VALIDATION_FAILED,
        WORKSPACE_VALIDATION_FAILED_MESSAGE,
    };
    match state {
        Running if failed == WORKSPACE_VALIDATION_FAILED_MESSAGE => vec![condition(
            "Ready",
            "False",
            CONDITION_WORKSPACE_VALIDATION_FAILED,
            failed,
        )],
        Running if !failed.is_empty() => vec![condition(
            "Ready",
            "False",
            CONDITION_EXITED,
            &format!("a container of the actor has no child: {failed}"),
        )],
        Running => vec![condition(
            "Ready",
            "True",
            REASON_RUNNING,
            "actor is running",
        )],
        // The reason the gateway's lifecycle recovery reads as a stop in flight.
        Suspending => vec![condition(
            "Suspended",
            "False",
            "PodTerminating",
            "actor is being checkpointed",
        )],
        Suspended if snapshot => vec![
            condition(
                "Suspended",
                "True",
                "Suspended",
                "actor is stopped; start it to boot it from its snapshot",
            ),
            condition("Ready", "False", CONDITION_STOPPED, "actor is stopped"),
        ],
        Suspended => vec![condition(
            "Ready",
            "False",
            "DependenciesNotReady",
            "actor has no snapshot; it boots at its start",
        )],
        Resuming => vec![condition(
            "Ready",
            "False",
            REASON_STARTING,
            "actor is booting",
        )],
        Reverting => vec![condition(
            "Ready",
            "False",
            REASON_STARTING,
            "actor is reverting to its snapshot",
        )],
        Crashed => vec![condition(
            "Ready",
            "False",
            CONDITION_EXITED,
            &format!(
                "actor crashed{}{crash}{}{failed}; it needs RevertActor before it can start",
                if crash.is_empty() { "" } else { ": " },
                if failed.is_empty() {
                    ""
                } else {
                    "; an agent reported: "
                }
            ),
        )],
        Deleting => vec![condition(
            "Ready",
            "False",
            CONDITION_STOPPED,
            "actor is being deleted",
        )],
        Unspecified => vec![condition(
            "Ready",
            "Unknown",
            "Unspecified",
            "actor state not reported",
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The gateway derives SandboxPhase from these (openshell-server
    // compute/mod.rs: derive_phase, is_terminal_failure_reason).
    #[test]
    fn actor_state_conditions_follow_the_gateway_phase_rules() {
        use ateapi::ActorState::{
            Crashed, Deleting, Resuming, Reverting, Running, Suspended, Suspending, Unspecified,
        };
        use openshell_core::driver_utils::{
            CONDITION_EXITED, CONDITION_STOPPED, CONDITION_WORKSPACE_VALIDATION_FAILED,
            WORKSPACE_VALIDATION_FAILED_MESSAGE,
        };
        // is_terminal_failure_reason's allowlist, lower-cased as it compares.
        const TRANSIENT: [&str; 8] = [
            "reconcilererror",
            "dependenciesnotready",
            "supervisornotconnected",
            "starting",
            "containerstarting",
            "containercreated",
            "healthcheckstarting",
            "inspectfailed",
        ];

        let states: Vec<ateapi::ActorState> = (0..)
            .map_while(|i| ateapi::ActorState::try_from(i).ok())
            .collect();
        assert_eq!(
            states.len(),
            8,
            "a new ActorState needs a row in the match below"
        );

        for (state, snapshot, failed) in states.iter().flat_map(|s| {
            [
                (*s, true, ""),
                (*s, false, ""),
                (*s, true, "no child"),
                (*s, false, "no child"),
            ]
        }) {
            let conds = actor_state_conditions(state, snapshot, "", failed);
            let has = |t: &str, s: &str| conds.iter().any(|c| c.r#type == t && c.status == s);
            let reason = |r: &str| conds.iter().any(|c| c.r#type == "Ready" && c.reason == r);
            for c in conds
                .iter()
                .filter(|c| c.r#type == "Ready" && c.status == "False")
            {
                let transient = TRANSIENT.contains(&c.reason.to_ascii_lowercase().as_str());
                let meant_as_error = c.reason == CONDITION_EXITED || c.reason == CONDITION_STOPPED;
                assert!(
                    transient || meant_as_error,
                    "{state:?}: Ready=False/{} would be a sticky Error",
                    c.reason
                );
            }
            match state {
                // The actor runs and a container of it does not.
                Running if !failed.is_empty() => {
                    assert!(reason(CONDITION_EXITED) && conds.len() == 1);
                    assert!(conds[0].message.ends_with(": no child"), "{conds:?}");
                }
                Running => assert!(has("Ready", "True")),
                // The stop in flight the gateway's recovery looks for.
                Suspending => {
                    assert!(
                        conds.iter().any(|c| c.r#type == "Suspended"
                            && c.status == "False"
                            && c.reason == "PodTerminating"),
                        "{state:?}"
                    );
                    assert_eq!(conds.len(), 1, "{state:?}");
                }
                // Stopped: the gateway ends the sessions of the sandbox.
                Suspended if snapshot => {
                    assert!(
                        has("Suspended", "True") && reason(CONDITION_STOPPED),
                        "{state:?}"
                    );
                }
                // The gateway waits for the first boot.
                Suspended => {
                    assert!(
                        reason("DependenciesNotReady") && conds.len() == 1,
                        "{state:?}"
                    );
                }
                // Nothing here may move a record the gateway holds Stopped.
                Resuming | Reverting => {
                    assert!(reason(REASON_STARTING) && conds.len() == 1, "{state:?}");
                }
                Crashed => {
                    assert!(reason(CONDITION_EXITED));
                    assert_eq!(
                        conds[0].message.contains("an agent reported: no child"),
                        !failed.is_empty(),
                        "{conds:?}"
                    );
                }
                Deleting | Unspecified => {
                    assert!(
                        !has("Ready", "True") && !has("Suspended", "True"),
                        "{state:?}"
                    );
                }
            }
        }

        // A supervisor that refused the working directory: a sticky Error
        // with OpenShell's reason and text.
        let refused = WORKSPACE_VALIDATION_FAILED_MESSAGE;
        let reason = CONDITION_WORKSPACE_VALIDATION_FAILED;
        assert_eq!(
            actor_state_conditions(Running, true, "", refused),
            [condition("Ready", "False", reason, refused)]
        );
        assert!(!TRANSIENT.contains(&reason.to_ascii_lowercase().as_str()));
    }
}
