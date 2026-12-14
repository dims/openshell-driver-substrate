// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The table from an actor's state to the conditions the gateway derives a
//! sandbox's phase from.

use std::collections::HashMap;

use openshell_core::proto::compute::v1::{DriverCondition, DriverSandbox, DriverSandboxStatus};

use crate::ateapi;
use crate::registry::Registry;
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
/// the last start, and `registry` has the cause of the sandbox: the failure
/// of the instance of its last launch in the supervisor pool.
pub(crate) fn actor_to_driver_sandbox(
    actor: &ateapi::Actor,
    names: &HashMap<String, String>,
    tickets: &Tickets,
    registry: &Registry,
) -> DriverSandbox {
    let meta = actor.metadata.clone().unwrap_or_default();
    let failed = tickets.failed(&meta.name, &meta.uid);
    let view = registry.view(&meta.name);
    let verdict = view.cause(&meta.uid).map(|cause| cause.text.as_str());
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
            verdict.unwrap_or_default(),
        )),
        workspace: meta.atespace,
    }
}

fn actor_to_driver_status(
    actor: &ateapi::Actor,
    failed: &str,
    verdict: &str,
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
            !status.snapshots.is_empty(),
            status.crash.as_ref().map_or("", |c| c.message.as_str()),
            failed,
            verdict,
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
/// `verdict` is the fixed text for the instance of the last launch, which
/// failed in the supervisor pool. It is an Error of a running actor, with
/// OpenShell's reason for a working directory that the sandbox refused. A
/// stopped or crashed actor keeps the text: the next launch has a new
/// instance.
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
    verdict: &str,
) -> Vec<DriverCondition> {
    use ateapi::ActorState::{
        Crashed, Deleting, Resuming, Reverting, Running, Suspended, Suspending, Unspecified,
    };
    use openshell_core::driver_utils::{
        CONDITION_EXITED, CONDITION_STOPPED, CONDITION_WORKSPACE_VALIDATION_FAILED,
        WORKSPACE_VALIDATION_FAILED_MESSAGE,
    };
    let verdict_reason = if verdict == WORKSPACE_VALIDATION_FAILED_MESSAGE {
        CONDITION_WORKSPACE_VALIDATION_FAILED
    } else {
        CONDITION_EXITED
    };
    match state {
        Running if !verdict.is_empty() => {
            vec![condition("Ready", "False", verdict_reason, verdict)]
        }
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
            if verdict.is_empty() {
                condition("Ready", "False", CONDITION_STOPPED, "actor is stopped")
            } else {
                condition("Ready", "False", verdict_reason, verdict)
            },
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
                "actor crashed{}{crash}{}{failed}{}{verdict}; it needs RevertActor before it can start",
                if crash.is_empty() { "" } else { ": " },
                if failed.is_empty() {
                    ""
                } else {
                    "; an agent reported: "
                },
                if verdict.is_empty() { "" } else { "; " }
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
    use crate::supervision::SUPERVISOR_FAILED;
    use crate::verdict::NOT_HOSTED;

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

        let refused = WORKSPACE_VALIDATION_FAILED_MESSAGE;
        for (state, snapshot, failed, verdict) in states.iter().flat_map(|s| {
            [
                (*s, true, "", ""),
                (*s, false, "", ""),
                (*s, true, "no child", ""),
                (*s, false, "no child", ""),
                (*s, true, "", refused),
                (*s, false, "no child", SUPERVISOR_FAILED),
                (*s, true, "", NOT_HOSTED),
            ]
        }) {
            let conds = actor_state_conditions(state, snapshot, "", failed, verdict);
            let has = |t: &str, s: &str| conds.iter().any(|c| c.r#type == t && c.status == s);
            let reason = |r: &str| conds.iter().any(|c| c.r#type == "Ready" && c.reason == r);
            let of_verdict = if verdict == refused {
                CONDITION_WORKSPACE_VALIDATION_FAILED
            } else {
                CONDITION_EXITED
            };
            for c in conds
                .iter()
                .filter(|c| c.r#type == "Ready" && c.status == "False")
            {
                let transient = TRANSIENT.contains(&c.reason.to_ascii_lowercase().as_str());
                let meant_as_error = c.reason == CONDITION_EXITED
                    || c.reason == CONDITION_STOPPED
                    || (c.reason == of_verdict && !verdict.is_empty());
                assert!(
                    transient || meant_as_error,
                    "{state:?}: Ready=False/{} would be a sticky Error",
                    c.reason
                );
            }
            match state {
                // The instance of the launch failed: the fixed text, with
                // OpenShell's reason for a refused working directory.
                Running if !verdict.is_empty() => {
                    assert_eq!(
                        conds,
                        [condition("Ready", "False", of_verdict, verdict)],
                        "{failed}"
                    );
                }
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
                // Stopped: the gateway ends the sessions of the sandbox. The
                // failure of the instance stays there to read.
                Suspended if snapshot => {
                    assert!(has("Suspended", "True") && conds.len() == 2, "{state:?}");
                    let ready = &conds[1];
                    if verdict.is_empty() {
                        assert_eq!(ready.reason, CONDITION_STOPPED);
                    } else {
                        assert_eq!(
                            (ready.reason.as_str(), ready.message.as_str()),
                            (of_verdict, verdict)
                        );
                    }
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
                    let message = &conds[0].message;
                    assert_eq!(
                        message.contains("an agent reported: no child"),
                        !failed.is_empty(),
                        "{conds:?}"
                    );
                    assert_eq!(
                        message.contains(&format!("; {verdict}; it needs")),
                        !verdict.is_empty(),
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
        assert!(
            !TRANSIENT.contains(
                &CONDITION_WORKSPACE_VALIDATION_FAILED
                    .to_ascii_lowercase()
                    .as_str()
            )
        );
    }

    #[test]
    fn the_failure_of_a_launch_is_of_the_actor_that_it_launched() {
        use crate::registry::tests::launched;
        use crate::registry::{Failed, View};
        use openshell_core::driver_utils::WORKSPACE_VALIDATION_FAILED_MESSAGE;

        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        registry.put("a", "name-of-a").unwrap();
        let launch = launched("a", "rt-0000000000000001");
        registry.put_launch("a", launch.clone()).unwrap();
        let text = WORKSPACE_VALIDATION_FAILED_MESSAGE.to_string();
        let fails = |view: &View| {
            Some(View {
                failed: Some(Failed::of(&launch, text)),
                ..view.clone()
            })
        };
        registry.change("a", fails).unwrap().unwrap();
        let ready = |uid: &str| {
            let actor = ateapi::Actor {
                metadata: Some(ateapi::ResourceMetadata {
                    name: "a".to_string(),
                    uid: uid.to_string(),
                    ..Default::default()
                }),
                status: Some(ateapi::ActorStatus {
                    state: ateapi::ActorState::Running as i32,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let tickets = Tickets::default();
            let sandbox = actor_to_driver_sandbox(&actor, &registry.names(), &tickets, &registry);
            let condition = sandbox.status.unwrap().conditions.remove(0);
            (condition.status, condition.message)
        };
        assert_eq!(
            ready("u1"),
            (
                "False".to_string(),
                WORKSPACE_VALIDATION_FAILED_MESSAGE.to_string()
            )
        );
        // A later actor of the name.
        assert_eq!(ready("u2").0, "True");
    }
}
