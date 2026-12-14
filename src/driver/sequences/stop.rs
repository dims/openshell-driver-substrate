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
}

#[tokio::test]
async fn a_stop_of_an_actor_that_resumes_sends_no_call() {
    let f = fixture();
    f.create("s1").await.unwrap();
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
            "SuspendActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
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
async fn stop_does_not_revert_a_later_actor_of_the_name_at_the_same_version() {
    let f = fixture();
    let t = template_name();
    f.fake.add_actor("s1", &t, ActorState::Crashed);
    f.fake.before("RevertActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Running);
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
}

#[tokio::test]
async fn stop_decides_again_and_start_fails_when_a_later_actor_has_the_name() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    let t = template_name();
    let again = move |state| move |fake: &FakeControl| fake.add_actor("s1", &t, state);

    // The stop reads the new actor and suspends it.
    f.fake
        .before("SuspendActor", again.clone()(ActorState::Running));
    f.stop("s1").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "SuspendActor s1",
            "GetActor s1",
            "SuspendActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));

    // The ticket of a start is bound to the actor it read.
    f.fake.before("ResumeActor", again(ActorState::Suspended));
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}
