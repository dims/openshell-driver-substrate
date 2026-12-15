// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The sequences of a stop, and the suspend that the driver refuses.

use super::*;

/// The refusal of a stop while the name has a later actor, with the uid
/// `uid`.
fn later_actor(uid: &str) -> String {
    format!(
        "the sandbox of s1 is of the actor with the uid uid-1, and the name has the actor with the uid {uid}"
    )
}

/// The uid of the actor that the fake makes after the ones of a create.
const LATER_UID: &str = "uid-3";

/// What a test makes of the actor `s1` of the fake.
type Edit = fn(&FakeControl);

/// The call ended with `code` and `text`.
#[track_caller]
fn ended(result: Result<(), Status>, code: Code, text: &str) {
    let err = result.unwrap_err();
    assert_eq!((err.code(), err.message()), (code, text));
}

/// The refusal of a stop whose read names no `what`.
fn names_no(what: &str) -> String {
    format!("a read of actor s1 names no {what}: the stop sends no call for it")
}

/// The refusal of a stop whose read names the activation `of`, which is
/// not the one of the stop.
fn another_activation(of: &str) -> String {
    format!("actor s1 has the activation {of}, and this stop is of another one")
}

/// The refusal of a stop that began to revert its actor, which is in
/// `state` now.
fn no_later_boot(state: &str) -> String {
    format!(
        "actor s1 is ACTOR_STATE_{state} after this stop began to revert it: the stop ends no later boot"
    )
}

/// The refusal of a stop of an actor in `state`.
fn not_stopped(state: &str) -> String {
    format!("actor s1 is ACTOR_STATE_{state}, and Substrate stops no actor in that state")
}

#[tokio::test]
async fn stop_suspends_and_reverts_a_crashed_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));

    f.start("s1", "generation-2").await.unwrap();
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.fake.take_calls();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "RevertActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(f.launch("s1").state, LaunchState::Retired);
}

#[tokio::test]
async fn a_stop_has_its_mark_with_the_target_before_the_call_and_confirms_it_after_the_answer() {
    // The launch names the boot, or the read of the stop does.
    for bound in [true, false] {
        let f = fixture();
        f.create("s1").await.unwrap();
        if !bound {
            f.names_no_activation();
        }
        let target = Target::Boot(f.fake.activation("s1"));
        // The mark that the registry has when Substrate gets the suspend.
        let at_suspend = Arc::new(Mutex::new(None));
        f.fake.before("SuspendActor", {
            let (registry, at_suspend) = (f.driver.registry.clone(), at_suspend.clone());
            move |_| *at_suspend.lock().unwrap() = registry.view("s1").unwrap().stop
        });
        f.stop("s1").await.unwrap();
        assert_eq!(
            *at_suspend.lock().unwrap(),
            pending(target.clone()),
            "{bound}"
        );
        assert_eq!(f.mark(), confirmed(target), "{bound}");
        // The launch of the next start ends the stop.
        f.start("s1", "generation-2").await.unwrap();
        assert_eq!(f.mark(), None, "{bound}");
    }
}

#[tokio::test]
async fn a_stop_marks_the_launch_before_the_suspend_and_the_pool_ends_the_instance_after_it() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    assert!(matches!(f.term(&launch), Term::Live { epoch: Some(_), .. }));

    // What the driver has when Substrate gets the suspend.
    let at_suspend = Arc::new(Mutex::new(None));
    f.fake.before("SuspendActor", {
        let (seen, at_suspend) = (seen_at(&f, &launch.route), at_suspend.clone());
        move |_| *at_suspend.lock().unwrap() = Some(seen())
    });
    f.stop("s1").await.unwrap();
    assert_eq!(
        *at_suspend.lock().unwrap(),
        Some((LaunchState::Stopping, false))
    );
    let stopped = Launched {
        state: LaunchState::Retired,
        ..launch.clone()
    };
    assert_eq!(f.launch("s1"), stopped);
    assert!(f.is_over(&launch));

    // A second stop has nothing to end, and sends no call. The stop stays
    // confirmed.
    let mark = f.mark();
    assert!(mark.as_ref().is_some_and(|stop| stop.confirmed));
    f.fake.take_calls();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.launch("s1"), stopped);
    assert_eq!(f.mark(), mark);
}

#[tokio::test(start_paused = true)]
async fn a_stop_whose_suspend_fails_leaves_the_launch_live_and_watched() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let at_suspend = Arc::new(Mutex::new(None));
    f.fake.before("SuspendActor", {
        let (seen, at_suspend) = (seen_at(&f, &launch.route), at_suspend.clone());
        move |_| *at_suspend.lock().unwrap() = Some(seen())
    });
    f.fake.fail_next("SuspendActor", no_connection());
    f.fake.take_calls();
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        *at_suspend.lock().unwrap(),
        Some((LaunchState::Stopping, false))
    );
    // One read after the suspend: the actor runs the boot of the launch.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    // The front has the route as before the stop. The stop is under way
    // still, and the gateway gets no Ready row.
    assert_eq!(f.launch("s1"), launch);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
    assert_eq!(f.mark(), pending(Target::Boot(f.fake.activation("s1"))));
    let progress = ["Suspended", "False", "PodNotTerminated"];
    assert_eq!(rows(&f.get("s1").await), [progress]);

    // The instance ends after that: the failure of the sandbox, beside
    // the stop. The driver suspends the boot, which is the one of the
    // stop.
    let refused = SandboxInstancePhaseReport::Failed {
        error: "image workspace validation failed: /srv".to_string(),
    };
    f.fake.take_calls();
    f.pooled.report(&launch, refused);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
    let failed = f.get("s1").await;
    let progress = ["Suspended", "False", "PodTerminating"];
    let cause = ["Ready", "False", CONDITION_WORKSPACE_VALIDATION_FAILED];
    assert_eq!(rows(&failed), [progress, cause]);
    let message = &failed.status.as_ref().unwrap().conditions[1].message;
    assert_eq!(message, WORKSPACE_VALIDATION_FAILED_MESSAGE);

    // The gateway stops the sandbox again: it is Stopped, and the text of
    // the failure stays there to read until the next start.
    f.stop("s1").await.unwrap();
    stopped_with(&f.get("s1").await, WORKSPACE_VALIDATION_FAILED_MESSAGE);
    f.start("s1", "generation-2").await.unwrap();
    assert!(has(&f.get("s1").await, "Ready", "True"));
}

#[tokio::test]
async fn a_stop_whose_answer_is_lost_ends_the_boot_of_an_actor_that_is_suspended() {
    // The call of the stop: for an actor that runs, and for one that
    // crashed.
    for rpc in ["SuspendActor", "RevertActor"] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        let boot = f.fake.activation("s1");
        let target = if rpc == "RevertActor" {
            f.fake.set_actor_state("s1", ActorState::Crashed);
            Target::Revert(Some(boot))
        } else {
            Target::Boot(boot)
        };
        f.fake.take_calls();
        // Substrate stopped the actor, and its answer did not come.
        f.fake.before(rpc, |fake| {
            fake.set_actor_state("s1", ActorState::Suspended);
        });
        f.fake.fail_next(rpc, no_connection());
        let err = f.stop("s1").await.unwrap_err();
        assert_eq!(err.code(), Code::Unavailable, "{rpc}");
        let call = format!("{rpc} s1");
        assert_eq!(
            f.fake.take_calls(),
            ["GetActor s1", call.as_str(), "GetActor s1"],
            "{rpc}"
        );
        assert!(f.is_over(&launch), "{rpc}");
        // The read after the call shows the actor suspended: the stop is
        // confirmed, also for the process after this one.
        for f in [&f, &f.again().await] {
            assert_eq!(f.mark(), confirmed(target.clone()), "{rpc}");
            stopped_with(&f.get("s1").await, "actor is stopped");
        }

        // A second stop sends no call and changes nothing.
        f.fake.take_calls();
        f.stop("s1").await.unwrap();
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{rpc}");
        assert_eq!(f.mark(), confirmed(target), "{rpc}");
    }
}

#[tokio::test]
async fn a_read_after_a_failed_call_that_does_not_show_its_actor_stopped_confirms_no_stop() {
    // What the read after the suspend shows, and the launch after it.
    let later_actor: Edit = |fake| fake.add_actor("s1", &template_name(), ActorState::Suspended);
    let no_uid: Edit = |fake| {
        fake.set_actor_state("s1", ActorState::Suspended);
        with_uid(fake, "");
    };
    let another_boot: Edit = |fake| {
        fake.set_actor_state("s1", ActorState::Suspended);
        fake.edit_actor("s1", |actor| {
            let status = actor.status.as_mut().unwrap();
            status.worker_assignment = Some(ateapi::WorkerAssignment {
                actor_activation_uid: "another-activation".to_string(),
                ..Default::default()
            });
        });
    };
    let crashed: Edit = |fake| fake.set_actor_state("s1", ActorState::Crashed);
    let cases = [
        (later_actor, LaunchState::Retired),
        (no_uid, LaunchState::Stopping),
        (another_boot, LaunchState::Retired),
        (crashed, LaunchState::Retired),
    ];
    for (case, (shows, after)) in cases.into_iter().enumerate() {
        let f = fixture();
        f.create("s1").await.unwrap();
        let kept = pending(Target::Boot(f.fake.activation("s1")));
        f.fake.take_calls();
        f.fake.before("SuspendActor", shows);
        f.fake.fail_next("SuspendActor", no_connection());
        let err = f.stop("s1").await.unwrap_err();
        assert_eq!(err.code(), Code::Unavailable, "{case}");
        assert_eq!(
            f.fake.take_calls(),
            ["GetActor s1", "SuspendActor s1", "GetActor s1"],
            "{case}"
        );
        // The mark stays pending, with its target.
        assert_eq!(f.mark(), kept, "{case}");
        assert_eq!(f.launch("s1").state, after, "{case}");
    }
}

#[tokio::test]
async fn a_stop_that_fails_with_no_read_of_the_actor_leaves_the_launch_stopping() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    f.fake.fail_next("SuspendActor", no_connection());
    // The read after the suspend fails too.
    f.fake.before("SuspendActor", move |fake| {
        fake.fail_next("GetActor", no_connection());
    });
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    let stopping = Launched {
        state: LaunchState::Stopping,
        ..launch.clone()
    };
    assert_eq!(f.launch("s1"), stopping);
    assert!(!f.admits(&launch) && !f.pooled.withdrawn(&launch.route));

    // The gateway stops the sandbox again: a stop of the same launch.
    f.stop("s1").await.unwrap();
    assert_eq!(f.launch("s1").state, LaunchState::Retired);
    assert!(f.pooled.withdrawn(&launch.route));
}

#[tokio::test(start_paused = true)]
async fn a_failed_stop_puts_back_the_launch_that_an_earlier_stop_left_stopping() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    // The gateway gives up a stop whose suspend has no answer yet.
    let _no_answer = f.fake.hold_next("SuspendActor");
    tokio::time::timeout(Duration::from_secs(5), f.stop("s1"))
        .await
        .unwrap_err();
    let stopping = Launched {
        state: LaunchState::Stopping,
        ..launch.clone()
    };
    assert_eq!(f.launch("s1"), stopping);
    assert!(!f.admits(&launch));

    // The suspend of the next stop fails, and the actor runs the boot of
    // the launch.
    f.fake.fail_next("SuspendActor", no_connection());
    f.fake.take_calls();
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.launch("s1"), launch);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
}

#[tokio::test]
async fn a_failed_suspend_leaves_a_launch_that_names_no_activation_stopping() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.names_no_activation();
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.fail_next("SuspendActor", no_connection());
    f.fake.take_calls();
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    // The read after the suspend names the activation of the call. The
    // launch does not say that this is its boot.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    let stopping = Launched {
        state: LaunchState::Stopping,
        ..launch.clone()
    };
    assert_eq!(f.launch("s1"), stopping);
    assert!(!f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
    assert_eq!(f.mark(), pending(target));

    // The process after this one has the target of the mark, and the
    // actor runs a later boot: the stop sends no call for it.
    let f = f.again().await;
    let later = a_later_boot(&f.fake);
    f.fake.take_calls();
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &another_activation(&later),
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_failed_suspend_ends_the_launch_when_the_read_after_it_shows_another_boot() {
    // The launch names the boot of the stop, or only the target does.
    for bound in [true, false] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = if bound {
            f.launch("s1")
        } else {
            f.names_no_activation()
        };
        f.fake.take_calls();
        f.fake.fail_next("SuspendActor", no_connection());
        f.fake
            .before("SuspendActor", |fake| drop(a_later_boot(fake)));
        let err = f.stop("s1").await.unwrap_err();
        assert_eq!(err.code(), Code::Unavailable, "{bound}");
        // No call names the later boot.
        assert_eq!(
            f.fake.take_calls(),
            ["GetActor s1", "SuspendActor s1", "GetActor s1"],
            "{bound}"
        );
        assert_eq!(f.state("s1"), Some(ActorState::Running), "{bound}");
        assert!(f.is_over(&launch), "{bound}");
        assert_eq!(f.mark(), None, "{bound}");
    }
}

#[tokio::test]
async fn a_read_after_a_failed_suspend_that_does_not_show_a_boot_changes_no_record() {
    let edits: [Edit; 2] = [no_activation, |fake| with_uid(fake, "")];
    for (case, edit) in edits.into_iter().enumerate() {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        let target = Target::Boot(f.fake.activation("s1"));
        f.fake.take_calls();
        f.fake.fail_next("SuspendActor", no_connection());
        f.fake.before("SuspendActor", edit);
        let err = f.stop("s1").await.unwrap_err();
        assert_eq!(err.code(), Code::Unavailable, "{case}");
        assert_eq!(
            f.fake.take_calls(),
            ["GetActor s1", "SuspendActor s1", "GetActor s1"],
            "{case}"
        );
        let stopping = Launched {
            state: LaunchState::Stopping,
            ..launch.clone()
        };
        // Also for the process after this one.
        for f in [&f, &f.again().await] {
            assert_eq!(f.launch("s1"), stopping, "{case}");
            assert!(
                !f.admits(&launch) && !f.pooled.withdrawn(&launch.route),
                "{case}"
            );
            assert_eq!(f.mark(), pending(target.clone()), "{case}");
        }
    }
}

#[tokio::test]
async fn a_stop_whose_first_read_fails_changes_no_record() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    f.fake.fail_next("GetActor", no_connection());
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    // The sandbox runs as before the stop.
    assert_eq!(f.launch("s1"), launch);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_changes_no_record_for_a_first_read_that_names_no_uid() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    with_uid(&f.fake, "");
    f.fake.take_calls();
    ended(f.stop("s1").await, Code::Unavailable, &names_no("uid"));
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    // The read shows no later actor: the sandbox runs as before the stop.
    assert_eq!(f.launch("s1"), launch);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_sends_no_call_for_a_first_read_that_names_no_version_or_no_activation() {
    use ActorState::{Crashed, Running};
    // The state of the actor, what its read lacks, and the launch after
    // the stop.
    let negative: Edit = |fake| {
        fake.edit_actor("s1", |actor| actor.metadata.as_mut().unwrap().version = -1);
    };
    let cases: [(ActorState, Edit, &str, LaunchState); 4] = [
        (Running, no_activation, "activation", LaunchState::Stopping),
        (Running, no_version, "version", LaunchState::Stopping),
        // A version is positive.
        (Running, negative, "version", LaunchState::Stopping),
        // A crashed actor has no boot, with no version too.
        (Crashed, no_version, "version", LaunchState::Retired),
    ];
    for (state, edit, what, after) in cases {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.names_no_activation();
        f.fake.set_actor_state("s1", state);
        edit(&f.fake);
        f.fake.take_calls();
        ended(f.stop("s1").await, Code::Unavailable, &names_no(what));
        let case = format!("{state:?} {what}");
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{case}");
        // The mark has no target: no read gave it one.
        assert_eq!(f.mark(), pending(Target::Unpinned), "{case}");
        let record = Launched {
            state: after,
            ..launch.clone()
        };
        assert_eq!(f.launch("s1"), record, "{case}");
        let over = after == LaunchState::Retired;
        assert_eq!(f.pooled.withdrawn(&launch.route), over, "{case}");
    }

    // The control: a crashed actor with a version gets its revert.
    let f = fixture();
    f.create("s1").await.unwrap();
    f.names_no_activation();
    f.fake.set_actor_state("s1", Crashed);
    f.fake.take_calls();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "RevertActor s1"]);
    assert_eq!(f.mark(), confirmed(Target::Revert(None)));
}

#[tokio::test]
async fn a_read_that_names_no_version_gives_a_stop_no_target() {
    for bound in [false, true] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let first = f.fake.activation("s1");
        let launch = if bound {
            f.launch("s1")
        } else {
            f.names_no_activation()
        };
        no_version(&f.fake);
        ended(f.stop("s1").await, Code::Unavailable, &names_no("version"));
        let kept = if bound {
            Target::Boot(first.clone())
        } else {
            Target::Unpinned
        };
        assert_eq!(f.mark(), pending(kept), "{bound}");

        // The actor crashed, and an operator reverted and resumed it.
        f.fake.set_actor_state("s1", ActorState::Crashed);
        let later = a_later_boot(&f.fake);
        assert_ne!(later, first);
        f.fake.take_calls();
        let stopped = f.stop("s1").await;
        if bound {
            // The launch names the boot of the stop: the later boot gets
            // no call.
            ended(
                stopped,
                Code::FailedPrecondition,
                &another_activation(&later),
            );
            assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
            assert_eq!(f.mark(), None);
        } else {
            // The first read with a version gives the target.
            stopped.unwrap();
            assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
            assert_eq!(f.mark(), confirmed(Target::Boot(later)));
        }
        assert!(f.is_over(&launch), "{bound}");
    }
}

#[tokio::test]
async fn a_stop_of_an_actor_that_resumes_sends_no_call_and_changes_no_record() {
    let f = fixture();
    f.create("s1").await.unwrap();
    // A start whose resume had no answer: its launch names no activation,
    // and the resume of the actor is under way. Substrate refuses a suspend.
    let launch = f.names_no_activation();
    f.fake.set_actor_state("s1", ActorState::Resuming);
    f.fake.take_calls();
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &not_stopped("RESUMING"),
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.launch("s1"), launch);
    assert_eq!(f.mark(), None);
    // The actor runs after that, and the front gets its route.
    f.fake.set_actor_state("s1", ActorState::Running);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
}

#[tokio::test]
async fn a_stop_of_an_actor_that_resumes_ends_a_mark_with_no_target_and_no_launch() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.names_no_activation();
    // A stop whose read named no activation: its mark has no target.
    no_activation(&f.fake);
    ended(
        f.stop("s1").await,
        Code::Unavailable,
        &names_no("activation"),
    );
    assert_eq!(f.mark(), pending(Target::Unpinned));
    let stopping = Launched {
        state: LaunchState::Stopping,
        ..launch.clone()
    };

    // No read showed a boot of the launch: an actor that resumes does not
    // prove that one ended.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    f.fake.take_calls();
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &not_stopped("RESUMING"),
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.launch("s1"), stopping);
    assert!(!f.pooled.withdrawn(&launch.route));
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_of_an_actor_in_a_delete_ends_its_mark_and_no_launch() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    // A stop whose suspend failed: its mark has the boot of the launch.
    f.fake.fail_next("SuspendActor", no_connection());
    f.stop("s1").await.unwrap_err();
    assert_eq!(f.mark(), pending(Target::Boot(f.fake.activation("s1"))));

    // Substrate has the actor DELETING before it ends the worker.
    f.fake.set_actor_state("s1", ActorState::Deleting);
    f.fake.take_calls();
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &not_stopped("DELETING"),
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.launch("s1"), launch);
    assert!(!f.pooled.withdrawn(&launch.route));
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_ends_the_launch_for_a_read_of_another_boot_that_names_no_state() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.fail_next("SuspendActor", no_connection());
    f.stop("s1").await.unwrap_err();
    assert!(f.admits(&launch));

    // The read names another boot than the one of the mark, and no state.
    let later = a_later_boot(&f.fake);
    f.fake.set_actor_state("s1", ActorState::Unspecified);
    f.fake.take_calls();
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &another_activation(&later),
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_of_an_actor_that_resumes_ends_the_launch_of_the_boot_that_its_mark_names() {
    // The stop before it left a mark with a target: the activation of a
    // read, or the revert. The launch names no activation.
    for reverts in [false, true] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.names_no_activation();
        let (rpc, target) = if reverts {
            f.fake.set_actor_state("s1", ActorState::Crashed);
            f.fake.set_actor_state("s1", ActorState::Reverting);
            ("RevertActor", Target::Revert(None))
        } else {
            ("SuspendActor", Target::Boot(f.fake.activation("s1")))
        };
        f.fake.fail_next(rpc, no_connection());
        f.stop("s1").await.unwrap_err();
        assert_eq!(f.launch("s1").state, LaunchState::Stopping, "{reverts}");
        assert_eq!(f.mark(), pending(target), "{reverts}");

        // The boot ended, and no list showed it. An actor resumes only
        // after its boot ended.
        f.fake.set_actor_state("s1", ActorState::Suspended);
        f.fake.set_actor_state("s1", ActorState::Resuming);
        f.fake.take_calls();
        ended(
            f.stop("s1").await,
            Code::FailedPrecondition,
            &not_stopped("RESUMING"),
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{reverts}");
        assert!(f.is_over(&launch), "{reverts}");
        assert_eq!(f.mark(), None, "{reverts}");

        // The stop of the boot after it changes nothing of that launch.
        f.fake.set_actor_state("s1", ActorState::Running);
        let later = Target::Boot(f.fake.activation("s1"));
        f.fake.fail_next("SuspendActor", no_connection());
        f.stop("s1").await.unwrap_err();
        assert_eq!(
            f.fake.take_calls(),
            ["GetActor s1", "SuspendActor s1", "GetActor s1"]
        );
        assert!(f.is_over(&launch), "{reverts}");
        assert_eq!(f.mark(), pending(later), "{reverts}");
    }
}

#[tokio::test]
async fn a_stop_of_an_actor_that_resumes_ends_the_launch_that_a_failed_stop_made_live_again() {
    for reopen in [false, true] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        f.fake.fail_next("SuspendActor", no_connection());
        f.stop("s1").await.unwrap_err();
        assert!(f.admits(&launch), "{reopen}");

        // The boot ended, and no list showed it.
        f.fake.set_actor_state("s1", ActorState::Suspended);
        f.fake.set_actor_state("s1", ActorState::Resuming);
        let again;
        let f = if reopen {
            again = f.again().await;
            &again
        } else {
            &f
        };
        f.fake.take_calls();
        ended(
            f.stop("s1").await,
            Code::FailedPrecondition,
            &not_stopped("RESUMING"),
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{reopen}");
        assert!(f.is_over(&launch), "{reopen}");
        assert_eq!(f.mark(), None, "{reopen}");
    }
}

#[tokio::test]
async fn a_first_stop_of_an_actor_that_resumes_ends_the_launch_that_names_a_boot() {
    for reopen in [false, true] {
        let f = fixture();
        f.create("s1").await.unwrap();
        // No stop marked the sandbox: the launch alone names the boot.
        let launch = f.launch("s1");
        assert!(launch.activation_uid.is_some() && f.mark().is_none());

        // An operator suspended and resumed the actor, and no list showed
        // it.
        f.fake.set_actor_state("s1", ActorState::Suspended);
        f.fake.set_actor_state("s1", ActorState::Resuming);
        let again;
        let f = if reopen {
            again = f.again().await;
            &again
        } else {
            &f
        };
        f.fake.take_calls();
        ended(
            f.stop("s1").await,
            Code::FailedPrecondition,
            &not_stopped("RESUMING"),
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{reopen}");
        assert!(f.is_over(&launch), "{reopen}");
        assert_eq!(f.mark(), None, "{reopen}");
    }
}

#[tokio::test]
async fn a_first_stop_ends_the_launch_for_a_read_of_another_boot_in_a_state_that_it_refuses() {
    for state in [ActorState::Deleting, ActorState::Unspecified] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        assert!(launch.activation_uid.is_some() && f.mark().is_none());

        // The read names another boot than the one of the launch.
        let later = a_later_boot(&f.fake);
        f.fake.set_actor_state("s1", state);
        f.fake.take_calls();
        ended(
            f.stop("s1").await,
            Code::FailedPrecondition,
            &another_activation(&later),
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{state:?}");
        assert!(f.is_over(&launch), "{state:?}");
        assert_eq!(f.mark(), None, "{state:?}");
    }
}

#[tokio::test]
async fn a_stop_keeps_its_mark_for_a_read_that_names_no_state() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.take_calls();
    f.fake.fail_next("SuspendActor", held());
    f.fake.before("SuspendActor", |fake| {
        fake.set_actor_state("s1", ActorState::Unspecified);
        no_activation(fake);
    });
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &not_stopped("UNSPECIFIED"),
    );
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.launch("s1").state, LaunchState::Stopping);
    assert_eq!(f.mark(), pending(target.clone()));

    // The same for the first read of the next stop.
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &not_stopped("UNSPECIFIED"),
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.mark(), pending(target));

    // The process after this one has the target: a later boot gets no call.
    let again = f.again().await;
    let later = a_later_boot(&f.fake);
    f.fake.take_calls();
    ended(
        again.stop("s1").await,
        Code::FailedPrecondition,
        &another_activation(&later),
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert!(again.is_over(&launch));
    assert_eq!(again.mark(), None);

    // The mark that a stop wrote before its read stays too.
    f.fake.set_actor_state("s1", ActorState::Unspecified);
    ended(
        again.stop("s1").await,
        Code::FailedPrecondition,
        &not_stopped("UNSPECIFIED"),
    );
    assert_eq!(again.mark(), pending(Target::Unpinned));
}

/// A stop of a sandbox whose name has a later actor, in `state`, before
/// the first read of the stop. `edit` changes what the read has of it.
async fn a_stop_reads_a_later_actor_of_the_name(state: ActorState, edit: Edit) {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.add_actor("s1", &template_name(), state);
    edit(&f.fake);
    f.fake.take_calls();
    // Each stop of the name is refused. The second one wrote its mark
    // before its read, for the actor of the record.
    for mark in [None, pending(Target::Unpinned)] {
        let refusal = later_actor(LATER_UID);
        ended(f.stop("s1").await, Code::FailedPrecondition, &refusal);
        // No call goes to the later actor, and the read needs no second one.
        assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
        assert_eq!(f.state("s1"), Some(state));
        // The boot of the launch is over, and no mark names the later actor.
        assert!(f.is_over(&launch));
        assert_eq!(f.mark(), mark);
    }
}

#[tokio::test]
async fn a_stop_suspends_no_later_actor_of_the_name_that_its_first_read_shows() {
    a_stop_reads_a_later_actor_of_the_name(ActorState::Running, |_| {}).await;
}

#[tokio::test]
async fn a_stop_reverts_no_later_actor_of_the_name_that_its_first_read_shows() {
    a_stop_reads_a_later_actor_of_the_name(ActorState::Crashed, |_| {}).await;
}

#[tokio::test]
async fn a_stop_ends_the_launch_for_a_later_actor_whose_read_names_no_version() {
    a_stop_reads_a_later_actor_of_the_name(ActorState::Running, no_version).await;
}

#[tokio::test]
async fn a_stop_of_an_actor_with_no_entry_is_refused_and_one_of_no_actor_is_not_found() {
    let f = fixture();
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    // An actor of this driver with no entry in the state directory: the
    // name does not say which actor the gateway made.
    f.fake
        .add_actor("s1", &template_name(), ActorState::Running);
    f.fake.take_calls();
    for _ in 0..2 {
        ended(
            f.stop("s1").await,
            Code::FailedPrecondition,
            "the driver has no sandbox for the actor s1 with the uid uid-1",
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
        assert!(!f.driver.registry.holds("s1"));
    }
}

#[tokio::test]
async fn a_stop_takes_no_later_actor_for_the_one_that_only_its_mark_names() {
    let f = fixture();
    // The entry has no launch: the first stop is one of the actor of its
    // read, and its mark names that actor.
    f.driver.registry.put("s1", "name-of-s1").unwrap();
    let t = template_name();
    f.fake.add_actor("s1", &t, ActorState::Running);
    let kept = pending(Target::Boot(f.fake.activation("s1")));
    f.fake.fail_next("SuspendActor", no_connection());
    f.stop("s1").await.unwrap_err();
    assert_eq!(f.mark(), kept);

    // A later actor has the name. Each stop is refused, also in the process
    // after this one, and no record names the later actor.
    f.fake.add_actor("s1", &t, ActorState::Running);
    let file = f._dir.path().join("sandboxes/s1.json");
    for f in [&f, &f.again().await] {
        f.fake.take_calls();
        let refusal = later_actor("uid-2");
        ended(f.stop("s1").await, Code::FailedPrecondition, &refusal);
        assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
        assert_eq!(f.mark(), kept);
        assert!(!std::fs::read_to_string(&file).unwrap().contains("uid-2"));
    }
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_stop_takes_no_later_actor_after_the_mark_that_alone_named_its_actor_went() {
    // What the actor of the mark does after the first stop, and the
    // refusal of the stop that reads it: that stop ends the mark.
    type Ends = fn(&FakeControl) -> String;
    let deletes: Ends = |fake| {
        fake.set_actor_state("s1", ActorState::Deleting);
        not_stopped("DELETING")
    };
    let resumes: Ends = |fake| {
        fake.set_actor_state("s1", ActorState::Suspended);
        fake.set_actor_state("s1", ActorState::Resuming);
        not_stopped("RESUMING")
    };
    let runs_another_boot: Ends = |fake| another_activation(&a_later_boot(fake));
    for (case, ends) in [deletes, resumes, runs_another_boot].iter().enumerate() {
        let f = fixture();
        // The entry has no launch: only the mark of the first stop names
        // the actor.
        f.driver.registry.put("s1", "name-of-s1").unwrap();
        let t = template_name();
        f.fake.add_actor("s1", &t, ActorState::Running);
        f.fake.fail_next("SuspendActor", no_connection());
        f.stop("s1").await.unwrap_err();
        let refusal = ends(&f.fake);
        f.fake.take_calls();
        ended(f.stop("s1").await, Code::FailedPrecondition, &refusal);
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{case}");
        assert_eq!(f.mark(), None, "{case}");

        // A later actor has the name. Each stop is refused, also in the
        // process after this one, and no record names the later actor.
        f.fake.add_actor("s1", &t, ActorState::Running);
        let file = f._dir.path().join("sandboxes/s1.json");
        for f in [&f, &f.again().await] {
            f.fake.take_calls();
            let refusal = later_actor("uid-2");
            ended(f.stop("s1").await, Code::FailedPrecondition, &refusal);
            assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{case}");
            assert_eq!(f.mark(), pending(Target::Unpinned), "{case}");
            let file = std::fs::read_to_string(&file).unwrap();
            assert!(!file.contains("uid-2"), "{case}: {file}");
        }
        assert_eq!(f.state("s1"), Some(ActorState::Running), "{case}");
    }
}

#[tokio::test]
async fn a_stop_before_the_first_snapshot_is_stopped_until_the_launch_of_the_next_start() {
    let f = fixture();
    f.create("s1").await.unwrap();
    // The worker of the actor died.
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.stop("s1").await.unwrap();
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    // The stop is confirmed: Stopped, with no snapshot.
    let stopped = [
        ["Suspended", "True", "Suspended"],
        ["Ready", "False", CONDITION_STOPPED],
    ];
    assert_eq!(rows(&f.get("s1").await), stopped);

    f.fake.take_calls();
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
    assert!(has(&f.get("s1").await, "Ready", "True"));

    // The worker of that boot died, and an operator reverted the actor.
    // The stop was of the boot before it: the sandbox waits for a start.
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.fake.set_actor_state("s1", ActorState::Suspended);
    let waits = ["Ready", "False", "DependenciesNotReady"];
    assert_eq!(rows(&f.get("s1").await), [waits]);
}

#[tokio::test]
async fn a_stop_is_ok_only_after_the_registry_has_it_as_confirmed() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.take_calls();
    // The registry cannot write the entry after the suspend.
    let blocked = f._dir.path().join("sandboxes/s1.json.tmp");
    f.fake.before("SuspendActor", {
        let blocked = blocked.clone();
        move |_| std::fs::create_dir(blocked).unwrap()
    });
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Internal);
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    // The stop is under way still: nothing says Stopped.
    assert_eq!(f.mark(), pending(target.clone()));
    assert_eq!(f.launch("s1").state, LaunchState::Stopping);
    assert!(!f.pooled.withdrawn(&launch.route));
    let progress = ["Suspended", "False", "PodTerminating"];
    assert_eq!(rows(&f.get("s1").await), [progress]);

    // The gateway sends the stop again: no call, and the stop is confirmed.
    std::fs::remove_dir(blocked).unwrap();
    f.fake.take_calls();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.mark(), confirmed(target));
    assert!(f.is_over(&launch));
    assert!(has(&f.get("s1").await, "Suspended", "True"));
}

#[tokio::test]
async fn a_lost_answer_ends_no_launch_after_a_confirm_that_the_registry_does_not_write() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.take_calls();
    // Substrate stopped the actor, and its answer did not come. The
    // registry cannot write the entry after the suspend.
    let blocked = f._dir.path().join("sandboxes/s1.json.tmp");
    f.fake.before("SuspendActor", {
        let blocked = blocked.clone();
        move |fake| {
            std::fs::create_dir(blocked).unwrap();
            fake.set_actor_state("s1", ActorState::Suspended);
        }
    });
    f.fake.fail_next("SuspendActor", no_connection());
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    // The stop is not confirmed, and nothing ends the launch after that:
    // the pool has the instance still.
    assert_eq!(f.mark(), pending(target.clone()));
    assert_eq!(f.launch("s1").state, LaunchState::Stopping);
    assert!(!f.pooled.withdrawn(&launch.route));

    // The gateway sends the stop again: no call, and the stop is confirmed.
    std::fs::remove_dir(blocked).unwrap();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.mark(), confirmed(target));
    assert!(f.is_over(&launch));
}

#[tokio::test(start_paused = true)]
async fn a_confirmed_stop_and_the_cause_that_it_acknowledged_end_at_a_later_boot_of_the_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let first = Target::Boot(f.fake.activation("s1"));
    // The instance of the boot fails, and the gateway stops the sandbox.
    let failed = SandboxInstancePhaseReport::Failed {
        error: "ended".to_string(),
    };
    f.pooled.report(&launch, failed);
    tokio::time::sleep(Duration::from_secs(3)).await;
    f.stop("s1").await.unwrap();
    let kept = || {
        let view = f.driver.registry.view("s1").unwrap();
        (view.failed.is_some(), view.stop)
    };
    let stopped = (true, confirmed(first));
    assert_eq!(kept(), stopped);

    // No refusal ends a confirmed stop. An actor in a state that Substrate
    // does not stop, and a read that fails:
    f.fake.set_actor_state("s1", ActorState::Resuming);
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &not_stopped("RESUMING"),
    );
    f.fake.fail_next("GetActor", no_connection());
    f.stop("s1").await.unwrap_err();
    // The same for a read that shows another actor.
    with_uid(&f.fake, "uid-9");
    let refusal = later_actor("uid-9");
    ended(f.stop("s1").await, Code::FailedPrecondition, &refusal);
    with_uid(&f.fake, "uid-1");
    assert_eq!(kept(), stopped);

    // The actor runs a later boot, which no start of the driver made. The
    // stop of that boot is a new one, and the cause of the boot before it
    // is gone.
    f.fake.set_actor_state("s1", ActorState::Running);
    let later = Target::Boot(f.fake.activation("s1"));
    f.fake.fail_next("SuspendActor", no_connection());
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(kept(), (false, pending(later)));
}

#[tokio::test]
async fn suspend_is_refused_and_touches_no_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    let request = SuspendSandboxRequest {
        sandbox: "s1".to_string(),
    };
    let status = f
        .driver
        .suspend_sandbox(Request::new(request))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
    assert!(f.fake.take_calls().is_empty());
}

#[tokio::test]
async fn stop_tries_once_more_after_aborted() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    for _ in 0..2 {
        f.fake.fail_next("SuspendActor", held());
    }
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "SuspendActor s1",
            "GetActor s1",
            "SuspendActor s1",
            "GetActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    let launch = f.launch("s1");
    assert_eq!(launch.state, LaunchState::Launched);
    assert!(f.admits(&launch));
}

#[tokio::test]
async fn a_stop_sends_one_call_when_the_read_after_aborted_names_no_version() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.take_calls();
    f.fake.fail_next("SuspendActor", held());
    f.fake.before("SuspendActor", no_version);
    ended(f.stop("s1").await, Code::Unavailable, &names_no("version"));
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.mark(), pending(target));
    assert_eq!(f.launch("s1").state, LaunchState::Stopping);
    assert!(!f.pooled.withdrawn(&launch.route));
}

#[tokio::test]
async fn a_stop_reads_no_third_time_when_the_read_after_aborted_names_no_uid() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.take_calls();
    f.fake.fail_next("SuspendActor", held());
    // The second read names no uid. A third one would name it again.
    f.fake.before("SuspendActor", |fake| {
        with_uid(fake, "");
        fake.before("GetActor", |fake| {
            fake.before("GetActor", |fake| with_uid(fake, "uid-1"));
        });
    });
    ended(f.stop("s1").await, Code::Unavailable, &names_no("uid"));
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.mark(), pending(target));
    assert_eq!(f.launch("s1").state, LaunchState::Stopping);
    assert!(!f.pooled.withdrawn(&launch.route));
}

#[tokio::test]
async fn a_stop_ends_the_launch_of_an_actor_that_resumes_after_aborted() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    // Another operation holds the actor, and the second read shows it. An
    // actor resumes only after its boot ended.
    f.fake.fail_next("SuspendActor", held());
    f.fake.before("SuspendActor", |fake| {
        fake.set_actor_state("s1", ActorState::Resuming);
    });
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &not_stopped("RESUMING"),
    );
    // No call after the second read, and no third read.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_whose_second_read_shows_a_later_actor_that_resumes_ends_its_boot() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.take_calls();
    let t = template_name();
    f.fake.before("SuspendActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Resuming);
    });
    // The uid of the read comes before its state.
    let refusal = later_actor(LATER_UID);
    ended(f.stop("s1").await, Code::FailedPrecondition, &refusal);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Resuming));
    assert!(f.is_over(&launch));
    // The mark names the actor of the record still.
    assert_eq!(f.mark(), pending(target));
}

#[tokio::test]
async fn stop_finishes_a_revert_that_an_earlier_call_left_under_way() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.set_actor_state("s1", ActorState::Reverting);
    f.fake.take_calls();
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "RevertActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn a_stop_sends_no_call_to_a_boot_that_is_not_the_one_of_its_launch() {
    for reopen in [false, true] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        // An operator's suspend and resume, and no poll of a watch since.
        let later = a_later_boot(&f.fake);
        f.fake.take_calls();
        ended(
            f.stop("s1").await,
            Code::FailedPrecondition,
            &another_activation(&later),
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{reopen}");
        assert_eq!(f.state("s1"), Some(ActorState::Running), "{reopen}");
        assert!(f.is_over(&launch), "{reopen}");
        assert_eq!(f.mark(), None, "{reopen}");

        // The stop after it has no launch: it is one of the boot of its
        // read.
        let again;
        let f = if reopen {
            again = f.again().await;
            &again
        } else {
            &f
        };
        f.fake.take_calls();
        f.stop("s1").await.unwrap();
        assert_eq!(
            f.fake.take_calls(),
            ["GetActor s1", "SuspendActor s1"],
            "{reopen}"
        );
        assert_eq!(f.mark(), confirmed(Target::Boot(later)), "{reopen}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_of_a_sandbox_that_failed_ends_only_the_boot_of_its_cause() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    // The instance of the boot fails: the sandbox has its cause.
    let failed = SandboxInstancePhaseReport::Failed {
        error: "ended".to_string(),
    };
    f.pooled.report(&launch, failed);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(f.driver.registry.view("s1").unwrap().failed.is_some());

    // An operator's suspend and resume. Each stop is one of the boot that
    // failed: the later boot gets no call.
    let later = a_later_boot(&f.fake);
    f.fake.take_calls();
    for _ in 0..2 {
        ended(
            f.stop("s1").await,
            Code::FailedPrecondition,
            &another_activation(&later),
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
        assert!(f.is_over(&launch));
        assert_eq!(f.mark(), None);
    }
    assert_eq!(f.state("s1"), Some(ActorState::Running));

    // An operator suspends the actor: the stop is confirmed with no call.
    f.fake.set_actor_state("s1", ActorState::Suspended);
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.mark(), confirmed(target));
}

#[tokio::test]
async fn a_stop_sends_no_second_call_to_a_boot_that_begins_after_its_first_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    // Substrate refuses the suspend: the actor has another version.
    let later = Arc::new(Mutex::new(String::new()));
    f.fake.before("SuspendActor", {
        let later = later.clone();
        move |fake| *later.lock().unwrap() = a_later_boot(fake)
    });
    let stopped = f.stop("s1").await;
    let refusal = another_activation(&later.lock().unwrap());
    ended(stopped, Code::FailedPrecondition, &refusal);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_that_reverts_sends_no_call_to_an_actor_that_runs_again_after_the_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.fake.take_calls();
    // An operator's revert and resume.
    f.fake.before("RevertActor", |fake| {
        fake.set_actor_state("s1", ActorState::Running);
    });
    let stopped = f.stop("s1").await;
    let later = f.fake.activation("s1");
    ended(
        stopped,
        Code::FailedPrecondition,
        &another_activation(&later),
    );
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "RevertActor s1", "GetActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_ends_the_launch_of_a_crashed_actor_before_its_revert() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.names_no_activation();
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.fake.take_calls();
    // What the driver has when Substrate gets the revert. Substrate
    // reverts the actor, an operator resumes it, and the answer is lost.
    let at_revert = Arc::new(Mutex::new(None));
    f.fake.before("RevertActor", {
        let (seen, registry) = (seen_at(&f, &launch.route), f.driver.registry.clone());
        let at_revert = at_revert.clone();
        move |fake| {
            *at_revert.lock().unwrap() = Some((seen(), registry.view("s1").unwrap().stop));
            a_later_boot(fake);
        }
    });
    f.fake.fail_next("RevertActor", no_connection());
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    let reverts = pending(Target::Revert(None));
    assert_eq!(
        *at_revert.lock().unwrap(),
        Some(((LaunchState::Retired, true), reverts.clone()))
    );
    // The read after the revert shows the actor in a later boot: the mark
    // stays pending.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "RevertActor s1", "GetActor s1"]
    );
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), reverts);

    // The process after this one: the stop began to revert the actor, and
    // it ends no boot after that.
    let again = f.again().await;
    assert_eq!(again.mark(), reverts);
    f.fake.take_calls();
    ended(
        again.stop("s1").await,
        Code::FailedPrecondition,
        &no_later_boot("RUNNING"),
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert!(again.is_over(&launch));
    assert_eq!(again.mark(), None);

    // The stop after it, in one more process, is one of the boot of its
    // read.
    let again = again.again().await;
    f.fake.take_calls();
    let later = Target::Boot(f.fake.activation("s1"));
    again.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
    assert_eq!(again.mark(), confirmed(later));
}

#[tokio::test]
async fn a_launch_of_a_crashed_actor_whose_read_names_no_version_does_not_come_back() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.names_no_activation();
    f.fake.set_actor_state("s1", ActorState::Crashed);
    no_version(&f.fake);
    ended(f.stop("s1").await, Code::Unavailable, &names_no("version"));
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), pending(Target::Unpinned));

    // An operator reverted and resumed the actor, and no list showed it
    // crashed. Then the process after this one.
    f.fake.set_actor_state("s1", ActorState::Reverting);
    let later = Target::Boot(a_later_boot(&f.fake));
    let again = f.again().await;
    f.fake.take_calls();
    f.fake.fail_next("SuspendActor", no_connection());
    let err = again.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(again.mark(), pending(later));
    assert!(again.is_over(&launch));
}

#[tokio::test]
async fn a_stop_ends_the_launch_of_an_actor_that_crashed_after_its_first_read() {
    // The first read shows the actor in this state, and the stop sends
    // this call for it.
    for (state, rpc) in [
        (ActorState::Running, "SuspendActor"),
        (ActorState::Reverting, "RevertActor"),
    ] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        let reverts = pending(Target::Revert(launch.activation_uid.clone()));
        f.fake.set_actor_state("s1", state);
        f.fake.take_calls();
        // The actor crashes before the call comes, and Substrate refuses
        // the call: it names the version of the read. What the driver has
        // when Substrate gets the revert after the second read.
        let at_revert = Arc::new(Mutex::new(None));
        f.fake.before(rpc, {
            let (seen, registry) = (seen_at(&f, &launch.route), f.driver.registry.clone());
            let at_revert = at_revert.clone();
            move |fake| {
                fake.set_actor_state("s1", ActorState::Crashed);
                fake.before("RevertActor", move |_| {
                    let mark = registry.view("s1").unwrap().stop;
                    *at_revert.lock().unwrap() = Some((seen(), mark));
                });
            }
        });
        f.stop("s1").await.unwrap();
        let call = format!("{rpc} s1");
        assert_eq!(
            f.fake.take_calls(),
            ["GetActor s1", &call, "GetActor s1", "RevertActor s1"],
            "{state:?}"
        );
        assert_eq!(
            *at_revert.lock().unwrap(),
            Some(((LaunchState::Retired, true), reverts)),
            "{state:?}"
        );
        assert!(f.is_over(&launch), "{state:?}");
    }
}

#[tokio::test]
async fn a_stop_whose_revert_fails_leaves_the_launch_stopping_for_an_actor_that_runs() {
    // The launch names the boot that the stop reverts, or no boot.
    for bound in [true, false] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = if bound {
            f.launch("s1")
        } else {
            f.names_no_activation()
        };
        // A revert of the actor is under way.
        if !bound {
            f.fake.set_actor_state("s1", ActorState::Crashed);
        }
        f.fake.set_actor_state("s1", ActorState::Reverting);
        f.fake.take_calls();
        // The revert of the stop fails. The read after it shows the actor
        // running: the boot of the launch again, or a later one.
        f.fake.fail_next("RevertActor", no_connection());
        f.fake.before("RevertActor", move |fake| {
            if bound {
                fake.edit_actor("s1", |actor| {
                    actor.status.as_mut().unwrap().state = ActorState::Running as i32;
                });
            } else {
                a_later_boot(fake);
            }
        });
        let err = f.stop("s1").await.unwrap_err();
        assert_eq!(err.code(), Code::Unavailable, "{bound}");
        assert_eq!(
            f.fake.take_calls(),
            ["GetActor s1", "RevertActor s1", "GetActor s1"],
            "{bound}"
        );
        // A stop that reverts never makes its launch live again.
        let stopping = Launched {
            state: LaunchState::Stopping,
            ..launch.clone()
        };
        assert_eq!(f.launch("s1"), stopping, "{bound}");
        assert!(!f.pooled.withdrawn(&launch.route), "{bound}");
        let target = Target::Revert(launch.activation_uid.clone());
        assert_eq!(f.mark(), pending(target), "{bound}");

        // The next stop ends no boot, and the launch is over.
        ended(
            f.stop("s1").await,
            Code::FailedPrecondition,
            &no_later_boot("RUNNING"),
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{bound}");
        assert!(f.is_over(&launch), "{bound}");
        assert_eq!(f.mark(), None, "{bound}");
    }
}

#[tokio::test]
async fn a_stop_that_ended_the_launch_itself_reverts_again_after_aborted() {
    // The control: the record has another launch at the second read.
    for other in [false, true] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        let target = Target::Revert(launch.activation_uid.clone());
        f.fake.set_actor_state("s1", ActorState::Crashed);
        f.fake.take_calls();
        f.fake.fail_next("RevertActor", held());
        let later = Launched {
            route: "a-later-route".to_string(),
            ..launch.clone()
        };
        f.fake.before("RevertActor", {
            let (registry, later) = (f.driver.registry.clone(), later.clone());
            move |fake| {
                fake.set_actor_state("s1", ActorState::Reverting);
                if other {
                    registry.put_launch("s1", later).unwrap();
                }
            }
        });
        let stopped = f.stop("s1").await;
        if other {
            let changed = "a launch of actor s1 began or ended during this call";
            ended(stopped, Code::Aborted, changed);
            assert_eq!(
                f.fake.take_calls(),
                ["GetActor s1", "RevertActor s1", "GetActor s1"]
            );
            assert_eq!(f.launch("s1"), later);
        } else {
            stopped.unwrap();
            assert_eq!(
                f.fake.take_calls(),
                [
                    "GetActor s1",
                    "RevertActor s1",
                    "GetActor s1",
                    "RevertActor s1"
                ]
            );
            assert_eq!(f.state("s1"), Some(ActorState::Suspended));
            assert_eq!(f.mark(), confirmed(target));
            assert!(f.is_over(&launch));
        }
    }
}

#[tokio::test]
async fn a_stop_that_reverts_ends_the_launch_when_the_actor_runs_after_it() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.names_no_activation();
    // A revert of the actor is under way, and its read names no activation.
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.fake.set_actor_state("s1", ActorState::Reverting);
    f.fake.take_calls();
    // The revert ends, and an operator resumes the actor.
    f.fake
        .before("RevertActor", |fake| drop(a_later_boot(fake)));
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &no_later_boot("RUNNING"),
    );
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "RevertActor s1", "GetActor s1"]
    );
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), None);

    // The stop of that boot fails: nothing of the launch changes.
    let later = Target::Boot(f.fake.activation("s1"));
    f.fake.fail_next("SuspendActor", no_connection());
    f.stop("s1").await.unwrap_err();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), pending(later));
}

#[tokio::test]
async fn a_stop_that_reverts_suspends_nothing_and_its_target_stays_across_a_restart() {
    // The launch names the boot that the stop reverts, or no boot.
    for bound in [true, false] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = if bound {
            f.launch("s1")
        } else {
            f.names_no_activation()
        };
        // The revert of the boot is under way, or the actor crashed.
        let state = if bound {
            ActorState::Reverting
        } else {
            ActorState::Crashed
        };
        f.fake.set_actor_state("s1", state);
        f.fake.fail_next("RevertActor", no_connection());
        f.stop("s1").await.unwrap_err();
        let target = Target::Revert(launch.activation_uid.clone());
        assert_eq!(f.mark(), pending(target), "{bound}");

        // The process after this one. The actor ran a later boot, and a
        // revert of that boot is under way.
        let again = f.again().await;
        let later = a_later_boot(&f.fake);
        f.fake.set_actor_state("s1", ActorState::Reverting);
        f.fake.take_calls();
        let refusal = if bound {
            another_activation(&later)
        } else {
            no_later_boot("REVERTING")
        };
        ended(again.stop("s1").await, Code::FailedPrecondition, &refusal);
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{bound}");
        assert!(again.is_over(&launch), "{bound}");
        assert_eq!(again.mark(), None, "{bound}");
    }

    // After Aborted, an actor that is in a suspend gets no call.
    let f = fixture();
    f.create("s1").await.unwrap();
    f.names_no_activation();
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.fake.take_calls();
    f.fake.before("RevertActor", |fake| {
        a_later_boot(fake);
        fake.set_actor_state("s1", ActorState::Suspending);
    });
    ended(
        f.stop("s1").await,
        Code::FailedPrecondition,
        &no_later_boot("SUSPENDING"),
    );
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "RevertActor s1", "GetActor s1"]
    );
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_with_no_launch_sends_no_call_to_a_later_actor_of_the_name() {
    let f = fixture();
    let t = template_name();
    // The driver has no launch for the actor: the stop is one of the actor
    // of its first read.
    f.driver.registry.put("s1", "name-of-s1").unwrap();
    f.fake.add_actor("s1", &t, ActorState::Crashed);
    f.fake.before("RevertActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Running);
    });
    let refusal = later_actor("uid-2");
    ended(f.stop("s1").await, Code::FailedPrecondition, &refusal);
    // Substrate refused the revert for the uid, and the second read shows
    // the later actor.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "RevertActor s1", "GetActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert_eq!(f.mark(), pending(Target::Revert(None)));
}

#[tokio::test]
async fn a_failed_stop_with_no_launch_keeps_its_mark_for_a_read_of_an_actor_that_runs() {
    let f = fixture();
    // The driver has no launch for the actor, and its entry names no actor:
    // the mark of the stop names the one of the read.
    f.driver.registry.put("s1", "name-of-s1").unwrap();
    f.fake
        .add_actor("s1", &template_name(), ActorState::Running);
    f.fake.fail_next("SuspendActor", no_connection());
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    // One read after the suspend: the actor runs, and the stop is not
    // confirmed.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.mark(), pending(Target::Boot(f.fake.activation("s1"))));
}

#[tokio::test]
async fn a_stop_sends_no_call_to_a_later_actor_of_the_name_and_a_start_fails_for_one() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.take_calls();
    let t = template_name();
    let again = move |state| move |fake: &FakeControl| fake.add_actor("s1", &t, state);

    // The stop is one of the boot of the launch. Its second read finds a
    // later actor, and no call goes to that one.
    f.fake
        .before("SuspendActor", again.clone()(ActorState::Running));
    let refusal = later_actor(LATER_UID);
    ended(f.stop("s1").await, Code::FailedPrecondition, &refusal);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    // The boot of the launch is over, and the mark names its actor still.
    assert!(f.is_over(&launch));
    assert_eq!(f.mark(), pending(target.clone()));

    // The next stop is one of the same record: no call for the later actor.
    ended(f.stop("s1").await, Code::FailedPrecondition, &refusal);
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.mark(), pending(target));

    // The ticket of a start is bound to the actor it read. An operator
    // suspended the later actor before it.
    f.fake.set_actor_state("s1", ActorState::Suspended);
    f.fake.before("ResumeActor", again(ActorState::Suspended));
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    // One read after the resume that failed.
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "GetActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}
