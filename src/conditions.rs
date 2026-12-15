// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The table from an actor's state to the conditions the gateway derives a
//! sandbox's phase from.

use openshell_core::proto::compute::v1::{DriverCondition, DriverSandbox, DriverSandboxStatus};

use crate::ateapi;
use crate::launches::activation;
use crate::lifecycle::another_boot;
use crate::registry::{Failed, LaunchState, Source, View};
use crate::tickets::Tickets;

/// `Ready` reasons the gateway treats as transient. Any reason not on its
/// allowlist (`is_terminal_failure_reason` in openshell-server) turns a
/// `Ready=False` condition into a sticky `Error`.
const REASON_RUNNING: &str = "ContainerRunning";
const REASON_STARTING: &str = "ContainerStarting";

/// The `Ready` reason for a container of the actor with no child.
const REASON_NO_CHILD: &str = "NoChild";
/// The `Ready` reason for an actor that runs with no launch of its boot.
const REASON_NO_LAUNCH: &str = "NoLaunch";

/// Project a Substrate `Actor` into the gateway-facing `DriverSandbox`
/// shape. The actor is named by the sandbox id; the gateway's own name for
/// it is in `view` when the driver recorded one, and the gateway takes the
/// name from every snapshot, so an actor with no recorded name shows under
/// its id. `spec` is `None`: the gateway already has the spec it gave us at
/// create time. `tickets` has what an agent of the actor reported since
/// the last start. `view` is what the registry has of the sandbox at the
/// moment of the read of `actor`: the caller took it before and after that
/// read, and the two are equal. Nothing for an actor with no entry.
pub(crate) fn actor_to_driver_sandbox(
    actor: &ateapi::Actor,
    tickets: &Tickets,
    view: Option<&View>,
) -> DriverSandbox {
    let meta = actor.metadata.clone().unwrap_or_default();
    let failed = tickets.failed(&meta.name, &meta.uid);
    let no_entry = View::default();
    let name = view.map(|view| view.name.as_str());
    DriverSandbox {
        id: meta.name.clone(),
        name: name
            .filter(|name| !name.is_empty())
            .unwrap_or(&meta.name)
            .to_string(),
        namespace: meta.atespace.clone(),
        spec: None,
        status: Some(actor_to_driver_status(
            actor,
            failed.as_deref().unwrap_or_default(),
            view.unwrap_or(&no_entry),
        )),
        workspace: meta.atespace,
    }
}

fn actor_to_driver_status(actor: &ateapi::Actor, failed: &str, view: &View) -> DriverSandboxStatus {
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
        conditions: actor_state_conditions(actor, failed, view),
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

/// The reason of the row of `cause`. The gateway has none of them on its
/// transient allowlist, and reads none of them as a stop that ended.
fn reason(cause: &Failed) -> &'static str {
    use openshell_core::driver_utils::{
        CONDITION_WORKSPACE_VALIDATION_FAILED, WORKSPACE_VALIDATION_FAILED_MESSAGE,
    };
    match cause.source {
        _ if cause.text == WORKSPACE_VALIDATION_FAILED_MESSAGE => {
            CONDITION_WORKSPACE_VALIDATION_FAILED
        }
        Source::Supervisor => "SupervisorFailed",
        Source::Agent => REASON_NO_CHILD,
    }
}

/// Conditions the gateway derives `SandboxPhase` from. `Ready=True` is
/// Ready. `Suspended=True` without `Ready=True` is Stopped. `Ready=False`
/// is a sticky Error unless its reason is on the gateway's transient
/// allowlist, so in-flight states carry a transient reason or no `Ready`
/// condition at all. While the gateway stops a sandbox, it reads
/// `Ready=False` with `ContainerExited` or `ContainerStopped` as the end
/// of the stop, before it reads a `Suspended=False` row as progress.
///
/// The first row that matches, for the actor of `actor` and what `view`
/// has of it:
/// - An explicit stop that is not confirmed, or a `stopping` launch of the
///   boot of a RUNNING actor: `Suspended=False`, and the cause of the
///   sandbox beside it. No row says Stopped before the registry has the
///   stop as confirmed. The row of a `stopping` launch has no time limit:
///   only a stop or a start of the sandbox ends it.
/// - The cause of the sandbox (`View::cause`): an Error with its text, in
///   each state, until an explicit stop acknowledges it.
/// - RUNNING is Ready. `failed` is the report of an agent: a container of
///   the actor has no child. The actor still runs, so Substrate's state
///   does not show it. It is an Error too, and the next start runs a new
///   child. An actor that runs with no launch of its boot that is
///   `launched` or `stopping` is an Error too: the pool has no instance
///   for its sandbox.
/// - A suspended actor with a confirmed stop is Stopped: `Ready=False`
///   with `ContainerStopped`, and the text of the cause that the stop
///   acknowledged as its message. One with a snapshot is Stopped too,
///   whoever suspended it: its next resume is a boot, and the agents get a
///   launch from a start of the gateway only. An actor with no snapshot
///   and no stop never ran to a suspend: after its create, and after the
///   revert of a crash before its first stop. That one waits for a start.
/// - A crashed actor is a deliberate Error: it needs `RevertActor`. Its
///   message carries Substrate's reason, when there is one.
fn actor_state_conditions(
    actor: &ateapi::Actor,
    failed: &str,
    view: &View,
) -> Vec<DriverCondition> {
    use ateapi::ActorState::{
        Crashed, Deleting, Resuming, Reverting, Running, Suspended, Suspending, Unspecified,
    };
    use openshell_core::driver_utils::CONDITION_STOPPED;
    let uid = actor.metadata.as_ref().map_or("", |m| m.uid.as_str());
    let status = actor.status.clone().unwrap_or_default();
    let state = status.state();
    let snapshot = !status.snapshots.is_empty();
    let crash = status.crash.as_ref().map_or("", |c| c.message.as_str());
    let row = |cause: &Failed| condition("Ready", "False", reason(cause), &cause.text);
    let cause = view.cause(uid).map(row);
    let stop = view.stop_of(uid);
    let pending = stop.is_some_and(|stop| !stop.confirmed);
    let confirmed = stop.is_some_and(|stop| stop.confirmed);
    // The launch that counts for a RUNNING actor: the one of its boot,
    // whose instance the pool has.
    let live = [LaunchState::Launched, LaunchState::Stopping];
    let launch = view.launch.as_ref().filter(|launch| {
        launch.actor_uid == uid
            && live.contains(&launch.state)
            && !another_boot(launch.activation_uid.as_deref(), activation(actor))
    });
    let stopping = launch.is_some_and(|launch| launch.state == LaunchState::Stopping);
    match state {
        Deleting => vec![condition(
            "Ready",
            "False",
            "ActorDeleting",
            "actor is being deleted",
        )],
        Unspecified => vec![condition(
            "Ready",
            "Unknown",
            "Unspecified",
            "actor state not reported",
        )],
        _ if pending || (state == Running && stopping) => {
            // The reasons the gateway's lifecycle recovery reads as a stop
            // in flight.
            let reason = match state {
                Running | Crashed | Resuming => "PodNotTerminated",
                _ => "PodTerminating",
            };
            let progress = condition(
                "Suspended",
                "False",
                reason,
                "a stop of the sandbox is under way",
            );
            std::iter::once(progress).chain(cause).collect()
        }
        _ if cause.is_some() => cause.into_iter().collect(),
        Running if !failed.is_empty() => vec![condition(
            "Ready",
            "False",
            REASON_NO_CHILD,
            &format!("a container of the actor has no child: {failed}"),
        )],
        Running if launch.is_none() => vec![condition(
            "Ready",
            "False",
            REASON_NO_LAUNCH,
            "the actor runs with no launch of its boot; stop the sandbox and start it again",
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
        Suspended if confirmed || snapshot => vec![
            condition(
                "Suspended",
                "True",
                "Suspended",
                if snapshot {
                    "actor is stopped; start it to boot it from its snapshot"
                } else {
                    "actor is stopped; it boots at its start"
                },
            ),
            condition(
                "Ready",
                "False",
                CONDITION_STOPPED,
                view.kept_cause(uid)
                    .map_or("actor is stopped", |cause| &cause.text),
            ),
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
            "ActorCrashed",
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::launched;
    use crate::registry::{ExplicitStop, Launched, Registry, Target};
    use crate::supervision::SUPERVISOR_FAILED;
    use crate::verdict::NOT_HOSTED;

    /// The actor `u1` in `state`, with a snapshot or none, and with the
    /// activation `names`.
    fn actor(state: ateapi::ActorState, snapshot: bool, names: Option<&str>) -> ateapi::Actor {
        ateapi::Actor {
            metadata: Some(ateapi::ResourceMetadata {
                name: "a".to_string(),
                uid: "u1".to_string(),
                ..Default::default()
            }),
            status: Some(ateapi::ActorStatus {
                state: state as i32,
                snapshots: vec![ateapi::Snapshot::default(); usize::from(snapshot)],
                worker_assignment: names.map(|names| ateapi::WorkerAssignment {
                    actor_activation_uid: names.to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The launch of the boot `x1` of the actor `u1`, in `state`.
    fn launch(state: LaunchState) -> Launched {
        Launched {
            state,
            activation_uid: Some("x1".to_string()),
            ..launched("a", "rt-0000000000000001")
        }
    }

    fn stop(uid: &str, confirmed: bool) -> Option<ExplicitStop> {
        Some(ExplicitStop {
            actor_uid: uid.to_string(),
            target: Target::Unpinned,
            confirmed,
        })
    }

    // The gateway derives SandboxPhase from these (openshell-server
    // compute/mod.rs: derive_phase, is_terminal_failure_reason,
    // driver_snapshot_confirms_stopped).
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
        // What the driver means as an Error.
        const ERRORS: [&str; 6] = [
            "SupervisorFailed",
            "NoChild",
            "NoLaunch",
            "ActorCrashed",
            "ActorDeleting",
            CONDITION_WORKSPACE_VALIDATION_FAILED,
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
        let cause = |text: &str| Some(Failed::of(&launch(LaunchState::Retired), text.to_string()));
        let of_u2 = |failed: Failed| Failed {
            actor_uid: "u2".to_string(),
            ..failed
        };
        let superseded = |failed: Failed| Failed {
            superseded: true,
            ..failed
        };
        let plain = View::default;
        // What the registry has, then what the rows show of it: a pending
        // stop, a confirmed one, the text of the cause, and a `stopping`
        // launch of the boot of the actor.
        let views = [
            (plain(), false, false, "", false),
            (
                View {
                    failed: cause(refused),
                    ..plain()
                },
                false,
                false,
                refused,
                false,
            ),
            (
                View {
                    failed: cause(SUPERVISOR_FAILED),
                    launch: Some(launch(LaunchState::Retired)),
                    ..plain()
                },
                false,
                false,
                SUPERVISOR_FAILED,
                false,
            ),
            (
                View {
                    stop: stop("u1", false),
                    ..plain()
                },
                true,
                false,
                "",
                false,
            ),
            (
                View {
                    failed: cause(NOT_HOSTED),
                    stop: stop("u1", false),
                    ..plain()
                },
                true,
                false,
                NOT_HOSTED,
                false,
            ),
            (
                View {
                    stop: stop("u1", true),
                    ..plain()
                },
                false,
                true,
                "",
                false,
            ),
            // The stop acknowledges the cause.
            (
                View {
                    failed: cause(SUPERVISOR_FAILED),
                    stop: stop("u1", true),
                    ..plain()
                },
                false,
                true,
                SUPERVISOR_FAILED,
                false,
            ),
            (
                View {
                    launch: Some(launch(LaunchState::Stopping)),
                    ..plain()
                },
                false,
                false,
                "",
                true,
            ),
            (
                View {
                    launch: Some(launch(LaunchState::Stopping)),
                    failed: cause(SUPERVISOR_FAILED),
                    ..plain()
                },
                false,
                false,
                SUPERVISOR_FAILED,
                true,
            ),
            // What is of another actor of the name, or of an earlier boot,
            // shows on no row.
            (
                View {
                    launch: Some(Launched {
                        actor_uid: "u2".to_string(),
                        ..launch(LaunchState::Stopping)
                    }),
                    failed: cause(SUPERVISOR_FAILED).map(of_u2),
                    stop: stop("u2", false),
                    ..plain()
                },
                false,
                false,
                "",
                false,
            ),
            (
                View {
                    launch: Some(Launched {
                        activation_uid: Some("x0".to_string()),
                        ..launch(LaunchState::Stopping)
                    }),
                    failed: cause(SUPERVISOR_FAILED).map(superseded),
                    stop: stop("u2", true),
                    ..plain()
                },
                false,
                false,
                "",
                false,
            ),
            (
                View {
                    launch: Some(launch(LaunchState::Launched)),
                    ..plain()
                },
                false,
                false,
                "",
                false,
            ),
        ];

        let cases = states.iter().flat_map(|state| {
            let reports = [
                ("", true),
                ("", false),
                ("no child", true),
                ("no child", false),
            ];
            reports.map(|(failed, snapshot)| (*state, failed, snapshot))
        });
        for (state, failed, snapshot) in cases {
            for (view, pending, confirmed, text, stopping) in &views {
                let (pending, confirmed, stopping) = (*pending, *confirmed, *stopping);
                let named = matches!(state, Running | Suspending | Reverting).then_some("x1");
                let conds = actor_state_conditions(&actor(state, snapshot, named), failed, view);
                let case = format!("{state:?} {failed:?} {snapshot} {view:?}: {conds:?}");
                let has = |t: &str, s: &str| conds.iter().any(|c| c.r#type == t && c.status == s);
                let is = |t: &str, s: &str, reason: &str| {
                    conds
                        .iter()
                        .any(|c| c.r#type == t && c.status == s && c.reason == reason)
                };
                for c in conds
                    .iter()
                    .filter(|c| c.r#type == "Ready" && c.status == "False")
                {
                    let transient = TRANSIENT.contains(&c.reason.to_ascii_lowercase().as_str());
                    let meant_as_error = ERRORS.contains(&c.reason.as_str())
                        || (c.reason == CONDITION_STOPPED && state == Suspended);
                    assert!(transient || meant_as_error, "a sticky Error: {case}");
                }
                // While the gateway stops a sandbox, a False row with one
                // of these reasons is the end of the stop.
                let ends = conds.iter().any(|c| {
                    c.status == "False"
                        && [CONDITION_EXITED, CONDITION_STOPPED].contains(&&*c.reason)
                });
                let stopped = state == Suspended && !pending && (confirmed || text.is_empty());
                assert_eq!(ends, stopped && (confirmed || snapshot), "{case}");
                assert!(!is("Ready", "False", CONDITION_EXITED), "{case}");
                // No row says Stopped before the stop is confirmed.
                assert!(!(pending && has("Suspended", "True")), "{case}");

                let of_cause = if *text == refused {
                    CONDITION_WORKSPACE_VALIDATION_FAILED
                } else {
                    "SupervisorFailed"
                };
                let cause_row = condition("Ready", "False", of_cause, text);
                let shows_cause = !text.is_empty() && !confirmed;
                let progress = pending || (stopping && state == Running);
                // The launch of the boot `x1` of the actor, whose instance
                // the pool has.
                let live = [LaunchState::Launched, LaunchState::Stopping];
                let counts = view.launch.as_ref().is_some_and(|launch| {
                    launch.actor_uid == "u1"
                        && launch.activation_uid.as_deref() == Some("x1")
                        && live.contains(&launch.state)
                });
                match state {
                    Deleting => {
                        assert!(
                            is("Ready", "False", "ActorDeleting") && conds.len() == 1,
                            "{case}"
                        );
                    }
                    Unspecified => {
                        assert!(
                            is("Ready", "Unknown", "Unspecified") && conds.len() == 1,
                            "{case}"
                        );
                    }
                    // The stop in flight the gateway's recovery looks for,
                    // and the cause beside it.
                    _ if progress => {
                        let reason = match state {
                            Running | Crashed | Resuming => "PodNotTerminated",
                            _ => "PodTerminating",
                        };
                        assert!(is("Suspended", "False", reason), "{case}");
                        assert_eq!(conds.len(), 1 + usize::from(shows_cause), "{case}");
                        assert_eq!(conds.contains(&cause_row), shows_cause, "{case}");
                    }
                    // The cause is an Error in each state, and no row says
                    // Stopped beside it.
                    _ if shows_cause => assert_eq!(conds, [cause_row], "{case}"),
                    // The actor runs and a container of it does not.
                    Running if !failed.is_empty() => {
                        assert!(
                            is("Ready", "False", "NoChild") && conds.len() == 1,
                            "{case}"
                        );
                        assert!(conds[0].message.ends_with(": no child"), "{case}");
                    }
                    // The pool has no instance for the boot of the actor.
                    Running if !counts => {
                        assert!(
                            is("Ready", "False", "NoLaunch") && conds.len() == 1,
                            "{case}"
                        );
                    }
                    Running => assert!(has("Ready", "True") && conds.len() == 1, "{case}"),
                    Suspending => {
                        assert!(is("Suspended", "False", "PodTerminating"), "{case}");
                        assert_eq!(conds.len(), 1, "{case}");
                    }
                    // Stopped: the gateway ends the sessions of the sandbox.
                    // The text of the cause that the stop acknowledged
                    // stays there to read.
                    Suspended if confirmed || snapshot => {
                        assert!(has("Suspended", "True") && conds.len() == 2, "{case}");
                        let message = if text.is_empty() {
                            "actor is stopped"
                        } else {
                            text
                        };
                        let stopped = condition("Ready", "False", CONDITION_STOPPED, message);
                        assert_eq!(conds[1], stopped, "{case}");
                    }
                    // The gateway waits for the first boot.
                    Suspended => {
                        assert!(is("Ready", "False", "DependenciesNotReady"), "{case}");
                        assert_eq!(conds.len(), 1, "{case}");
                    }
                    // Nothing here may move a record the gateway holds Stopped.
                    Resuming | Reverting => {
                        assert!(
                            is("Ready", "False", REASON_STARTING) && conds.len() == 1,
                            "{case}"
                        );
                    }
                    Crashed => {
                        assert!(
                            is("Ready", "False", "ActorCrashed") && conds.len() == 1,
                            "{case}"
                        );
                        let message = &conds[0].message;
                        assert_eq!(
                            message.contains("an agent reported: no child"),
                            !failed.is_empty(),
                            "{case}"
                        );
                    }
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
            let view = registry.view("a");
            let sandbox = actor_to_driver_sandbox(&actor, &tickets, view.as_ref());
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
        // A later actor of the name: the launch is not one of its boot.
        assert_ne!(ready("u2").1, WORKSPACE_VALIDATION_FAILED_MESSAGE);
    }
}
