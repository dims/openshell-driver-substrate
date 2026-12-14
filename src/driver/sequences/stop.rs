// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The sequences of a stop, and the suspend that the driver refuses.

use super::*;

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
async fn a_stop_marks_the_launch_before_the_suspend_and_the_pool_ends_the_instance_after_it() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let route = std::slice::from_ref(&launch.route);
    let term = || {
        f.pooled
            .launches
            .terms(route)
            .unwrap()
            .routes
            .remove(&launch.route)
    };
    assert!(matches!(term(), Some(Term::Live { epoch: Some(_), .. })));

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
    assert!(f.pooled.withdrawn(&launch.route));
    assert!(!f.admits(&launch));
    assert_eq!(term(), Some(Term::Gone));

    // A second stop has nothing to end.
    f.stop("s1").await.unwrap();
    assert_eq!(f.launch("s1"), stopped);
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
    f.fake
        .fail_next("SuspendActor", Status::unavailable("no connection"));
    f.fake.take_calls();
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        *at_suspend.lock().unwrap(),
        Some((LaunchState::Stopping, false))
    );
    // One read after the suspend: the actor of the launch runs.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    // The sandbox runs as before the stop.
    assert_eq!(f.launch("s1"), launch);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
    assert!(has(&f.get("s1").await, "Ready", "True"));

    // The instance ends after that: the failure of the sandbox.
    let refused = SandboxInstancePhaseReport::Failed {
        error: "image workspace validation failed: /srv".to_string(),
    };
    f.pooled.report(&launch, refused);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let failed = f.get("s1").await;
    let [ready] = failed.status.as_ref().unwrap().conditions.as_slice() else {
        panic!("{failed:?}");
    };
    assert_eq!(
        [&ready.r#type, &ready.status, &ready.reason, &ready.message],
        [
            "Ready",
            "False",
            CONDITION_WORKSPACE_VALIDATION_FAILED,
            WORKSPACE_VALIDATION_FAILED_MESSAGE
        ]
    );

    // The gateway stops the sandbox: it is Stopped, and the failure stays
    // there to read until the next start.
    f.stop("s1").await.unwrap();
    let stopped = f.get("s1").await;
    assert!(has(&stopped, "Suspended", "True"), "{stopped:?}");
    let ready = &stopped.status.as_ref().unwrap().conditions[1];
    assert_eq!(ready.message, WORKSPACE_VALIDATION_FAILED_MESSAGE);
    f.start("s1", "generation-2").await.unwrap();
    assert!(has(&f.get("s1").await, "Ready", "True"));
    assert_eq!(f.launch("s1").failure, None);
}

#[tokio::test]
async fn a_stop_whose_answer_is_lost_ends_the_boot_of_an_actor_that_is_suspended() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    // Substrate suspended the actor, and its answer did not come.
    f.fake.before("SuspendActor", |fake| {
        fake.set_actor_state("s1", ActorState::Suspended);
    });
    f.fake
        .fail_next("SuspendActor", Status::unavailable("no connection"));
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    let retired = Launched {
        state: LaunchState::Retired,
        ..launch.clone()
    };
    assert_eq!(f.launch("s1"), retired);
    assert!(f.pooled.withdrawn(&launch.route) && !f.admits(&launch));
}

#[tokio::test]
async fn a_stop_that_fails_with_no_read_of_the_actor_leaves_the_launch_stopping() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    let no_connection = || Status::unavailable("no connection");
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

    // The suspend of the next stop fails, and the actor of the launch runs.
    f.fake
        .fail_next("SuspendActor", Status::unavailable("no connection"));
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
async fn a_stop_whose_first_read_fails_changes_no_record() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    f.fake
        .fail_next("GetActor", Status::unavailable("no connection"));
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    // The sandbox runs as before the stop.
    assert_eq!(f.launch("s1"), launch);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
}

#[tokio::test]
async fn a_stop_of_an_actor_that_resumes_sends_no_call_and_changes_no_record() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    // A resume of the actor is under way: Substrate refuses a suspend.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    f.fake.take_calls();
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(
        (err.code(), err.message()),
        (
            Code::FailedPrecondition,
            "actor s1 is ACTOR_STATE_RESUMING, and Substrate stops no actor in that state"
        )
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.launch("s1"), launch);
    // The actor runs after that, and the front gets its route.
    f.fake.set_actor_state("s1", ActorState::Running);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
}

/// A stop of a sandbox whose name has a later actor, in `state`, before
/// the first read of the stop.
async fn a_stop_reads_a_later_actor_of_the_name(state: ActorState) {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.add_actor("s1", &template_name(), state);
    f.fake.take_calls();
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(
        (err.code(), err.message()),
        (Code::Aborted, "the name s1 has a later actor")
    );
    // No call goes to the later actor, and the read needs no second one.
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.state("s1"), Some(state));
    // The boot of the launch is over.
    let retired = Launched {
        state: LaunchState::Retired,
        ..launch.clone()
    };
    assert_eq!(f.launch("s1"), retired);
    assert!(f.pooled.withdrawn(&launch.route));
}

#[tokio::test]
async fn a_stop_suspends_no_later_actor_of_the_name_that_its_first_read_shows() {
    a_stop_reads_a_later_actor_of_the_name(ActorState::Running).await;
}

#[tokio::test]
async fn a_stop_reverts_no_later_actor_of_the_name_that_its_first_read_shows() {
    a_stop_reads_a_later_actor_of_the_name(ActorState::Crashed).await;
}

#[tokio::test]
async fn a_stop_before_the_first_snapshot_leaves_a_sandbox_that_waits_for_its_start() {
    let f = fixture();
    f.create("s1").await.unwrap();
    // The worker of the actor died.
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.stop("s1").await.unwrap();
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    let waits = f.get("s1").await;
    assert!(!has(&waits, "Suspended", "True"), "{waits:?}");
    let reason = &waits.status.as_ref().unwrap().conditions[0].reason;
    assert_eq!(reason, "DependenciesNotReady");

    f.fake.take_calls();
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
    assert!(has(&f.get("s1").await, "Ready", "True"));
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
        f.fake.fail_next(
            "SuspendActor",
            Status::aborted("another operation is in progress for this actor"),
        );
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
async fn a_stop_sends_no_second_call_to_an_actor_that_resumes_after_aborted() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    // Another operation holds the actor, and the second read shows it.
    f.fake.fail_next(
        "SuspendActor",
        Status::aborted("another operation is in progress for this actor"),
    );
    f.fake.before("SuspendActor", |fake| {
        fake.set_actor_state("s1", ActorState::Resuming);
    });
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(
        (err.code(), err.message()),
        (
            Code::FailedPrecondition,
            "actor s1 is ACTOR_STATE_RESUMING, and Substrate stops no actor in that state"
        )
    );
    // No call after the second read, and no third read.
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
}

#[tokio::test]
async fn a_stop_whose_second_read_shows_a_later_actor_that_resumes_ends_its_boot() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    let t = template_name();
    f.fake.before("SuspendActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Resuming);
    });
    let err = f.stop("s1").await.unwrap_err();
    // The uid of the read comes before its state.
    assert_eq!(
        (err.code(), err.message()),
        (Code::Aborted, "the name s1 has a later actor")
    );
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Resuming));
    let retired = Launched {
        state: LaunchState::Retired,
        ..launch.clone()
    };
    assert_eq!(f.launch("s1"), retired);
    assert!(f.pooled.withdrawn(&launch.route));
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
async fn stop_does_not_revert_an_actor_that_runs_again_after_the_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.set_actor_state("s1", ActorState::Crashed);
    f.fake.take_calls();
    // An operator's revert and resume.
    f.fake.before("RevertActor", |fake| {
        fake.set_actor_state("s1", ActorState::Running);
    });
    f.stop("s1").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "RevertActor s1",
            "GetActor s1",
            "SuspendActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn a_stop_with_no_launch_sends_no_call_to_a_later_actor_of_the_name() {
    let f = fixture();
    let t = template_name();
    // The driver has no launch for the actor: the stop is one of the actor
    // of its first read.
    f.fake.add_actor("s1", &t, ActorState::Crashed);
    f.fake.before("RevertActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Running);
    });
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(
        (err.code(), err.message()),
        (Code::Aborted, "the name s1 has a later actor")
    );
    // Substrate refused the revert for the uid, and the second read shows
    // the later actor.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "RevertActor s1", "GetActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_failed_stop_with_no_launch_reads_the_actor_one_time() {
    let f = fixture();
    // The driver has no launch for the actor.
    f.fake
        .add_actor("s1", &template_name(), ActorState::Running);
    f.fake
        .fail_next("SuspendActor", Status::unavailable("no connection"));
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    // No launch to decide on: no read after the suspend.
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
}

#[tokio::test]
async fn a_stop_sends_no_call_to_a_later_actor_of_the_name_and_a_start_fails_for_one() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    let t = template_name();
    let again = move |state| move |fake: &FakeControl| fake.add_actor("s1", &t, state);

    // The stop is one of the boot of the launch. Its second read finds a
    // later actor, and no call goes to that one.
    f.fake
        .before("SuspendActor", again.clone()(ActorState::Running));
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!(
        (err.code(), err.message()),
        (Code::Aborted, "the name s1 has a later actor")
    );
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    // The boot of the launch is over.
    assert_eq!(f.launch("s1").state, LaunchState::Retired);
    assert!(f.pooled.withdrawn(&launch.route));

    // The next stop has no launch, and it is one of the later actor.
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));

    // The ticket of a start is bound to the actor it read.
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
