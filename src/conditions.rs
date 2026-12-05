// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The table from an actor's state to the conditions the gateway derives a
//! sandbox's phase from.

use std::collections::{HashMap, HashSet};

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
    stopped: &HashSet<String>,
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
            stopped.contains(&meta.name),
            failed.as_deref().unwrap_or_default(),
        )),
        workspace: meta.atespace,
    }
}

fn actor_to_driver_status(
    actor: &ateapi::Actor,
    gateway_stopped: bool,
    failed: &str,
) -> DriverSandboxStatus {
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
            gateway_stopped,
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
/// is an Error too, and the next start runs a new child.
///
/// A stop retires the sandbox's credentials on the gateway. While
/// `gateway_stopped` holds, from the stop to the next start, a running,
/// resuming, reverting or suspended actor is therefore Stopped whatever
/// Substrate did with it, and a suspending one shows the `PodTerminating`
/// row the gateway's recovery reads as a stop in flight. A suspension the
/// gateway did not ask for (`gateway_stopped` false: an operator or a policy
/// on the Substrate side) is reported as Provisioning instead: the
/// supervisor inside the snapshot still holds valid credentials, and the
/// gateway is Ready again when Substrate resumes the actor and the
/// supervisor reconnects.
fn actor_state_conditions(
    state: ateapi::ActorState,
    gateway_stopped: bool,
    crash: &str,
    failed: &str,
) -> Vec<DriverCondition> {
    use ateapi::ActorState::{
        Crashed, Deleting, Resuming, Reverting, Running, Suspended, Suspending, Unspecified,
    };
    use openshell_core::driver_utils::{CONDITION_EXITED, CONDITION_STOPPED};
    match state {
        // A gateway stop holds whatever Substrate does with the actor.
        Running | Resuming | Reverting | Suspended if gateway_stopped => vec![
            condition(
                "Suspended",
                "True",
                "Suspended",
                "actor is stopped by the gateway; start it to resume",
            ),
            condition(
                "Ready",
                "False",
                CONDITION_STOPPED,
                "actor is stopped by the gateway",
            ),
        ],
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
        Suspending if gateway_stopped => vec![condition(
            "Suspended",
            "False",
            "PodTerminating",
            "actor is being checkpointed",
        )],
        Suspending | Suspended => vec![condition(
            "Ready",
            "False",
            "DependenciesNotReady",
            "actor is checkpointed by Substrate; it is back when Substrate resumes it",
        )],
        Resuming => vec![condition(
            "Ready",
            "False",
            REASON_STARTING,
            "actor is being restored",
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
        use openshell_core::driver_utils::{CONDITION_EXITED, CONDITION_STOPPED};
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

        for (state, gateway_stopped, failed) in states.iter().flat_map(|s| {
            [
                (*s, true, ""),
                (*s, false, ""),
                (*s, true, "no child"),
                (*s, false, "no child"),
            ]
        }) {
            let conds = actor_state_conditions(state, gateway_stopped, "", failed);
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
                // A gateway stop holds whatever Substrate does with the actor.
                Running | Resuming | Reverting | Suspended if gateway_stopped => {
                    assert!(
                        has("Suspended", "True") && !has("Ready", "True"),
                        "{state:?}"
                    );
                }
                // The stop in flight the gateway's recovery looks for.
                Suspending if gateway_stopped => {
                    assert!(
                        conds.iter().any(|c| c.r#type == "Suspended"
                            && c.status == "False"
                            && c.reason == "PodTerminating"),
                        "{state:?}"
                    );
                }
                // The actor runs and a container of it does not.
                Running if !failed.is_empty() => {
                    assert!(reason(CONDITION_EXITED) && conds.len() == 1);
                    assert!(conds[0].message.ends_with(": no child"), "{conds:?}");
                }
                Running => assert!(has("Ready", "True")),
                // Substrate's own suspension keeps the gateway waiting, with
                // the credentials valid; the gateway's is a stop.
                Suspending | Suspended => {
                    assert!(
                        reason("DependenciesNotReady") && !has("Suspended", "True"),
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
    }
}
