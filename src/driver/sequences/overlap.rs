// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! A call acts only on the boot that it saw before its read. The calls of
//! one sandbox have one order, so no other call and no watch poll writes
//! its record during a call. The guards of a call stay, and a hook of the
//! fake writes the record here.

use super::*;

const CHILD_ENDED: &str = "the child ended";

/// An agent of the boot of `live` says that its child ended.
fn child_ended(f: &Fixture, live: Launched) -> Launched {
    let about = Some(live.generation.as_str());
    let reported = reported(&f.pooled.launches, about, CHILD_ENDED);
    assert_eq!(reported, Reported::First);
    live
}

/// The registry has a later launch of `s1` at the next `GetActor`: after
/// the call took what it saw, and before its read. The later launch.
fn a_later_launch_before_the_next_read(f: &Fixture) -> Launched {
    let later = Launched {
        route: "a-later-route".to_string(),
        ..f.launch("s1")
    };
    f.fake.before("GetActor", {
        let (registry, later) = (f.driver.registry.clone(), later.clone());
        move |_| drop(registry.put_launch("s1", later).unwrap())
    });
    later
}

/// As `a_later_launch_before_the_next_read`, at the second read of a
/// create again: its first read is before what the create saw.
fn a_later_launch_before_the_second_read(f: &Fixture) -> Launched {
    let later = Launched {
        route: "a-later-route".to_string(),
        ..f.launch("s1")
    };
    f.fake.before("GetActor", {
        let (registry, later) = (f.driver.registry.clone(), later.clone());
        move |fake| {
            fake.before("GetActor", move |_| {
                drop(registry.put_launch("s1", later).unwrap());
            });
        }
    });
    later
}

const LAUNCH_CHANGED: &str = "a launch of actor s1 began or ended during this call";

/// The driver refused a call: `ended`. The launch `later` is as the
/// registry got it, its route is not withdrawn, and the report of the agent
/// stays: no start got a ticket.
fn refused_and_left(f: &Fixture, ended: Result<(), Status>, later: &Launched) {
    let err = ended.unwrap_err();
    assert_eq!((err.code(), err.message()), (Code::Aborted, LAUNCH_CHANGED));
    assert_eq!(f.launch("s1"), *later);
    assert!(!f.pooled.withdrawn(&later.route));
    assert_eq!(cause_text(f).as_deref(), Some(CHILD_ENDED));
}

#[tokio::test]
async fn a_start_ends_no_launch_that_began_after_it_took_what_it_saw() {
    let f = fixture();
    f.create("s1").await.unwrap();
    child_ended(&f, f.launch("s1"));
    f.fake.take_calls();
    let later = a_later_launch_before_the_next_read(&f);
    let started = f.start("s1", "generation-2").await;
    refused_and_left(&f, started, &later);
    // No call for the actor.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_create_again_ends_no_launch_that_began_after_it_took_what_it_saw() {
    let f = fixture();
    f.create("s1").await.unwrap();
    child_ended(&f, f.launch("s1"));
    let later = a_later_launch_before_the_second_read(&f);
    let created = f.create("s1").await;
    refused_and_left(&f, created, &later);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_start_of_an_actor_that_resumes_gets_no_ticket_when_a_launch_began_after_what_it_saw() {
    let f = fixture();
    f.create("s1").await.unwrap();
    child_ended(&f, f.launch("s1"));
    f.stop("s1").await.unwrap();
    // A resume of the actor is under way at the read of the start, which
    // calls no stop for it.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    f.fake.take_calls();
    let later = a_later_launch_before_the_next_read(&f);
    let started = f.start("s1", "generation-2").await;
    refused_and_left(&f, started, &later);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1"]
    );
}

#[tokio::test]
async fn a_stop_whose_launch_ended_before_its_read_sends_no_call_to_a_later_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    // After the stop took the route of the boot, and before its read: the
    // boot ends, and the name has a later actor with no launch yet.
    let (launches, t) = (f.pooled.launches.clone(), template_name());
    f.fake.before("GetActor", move |fake| {
        launches.retire("s1", "delete");
        fake.add_actor("s1", &t, ActorState::Running);
    });
    // The uid of the read comes before the change of the launch.
    let err = f.stop("s1").await.unwrap_err();
    let later = "the sandbox of s1 is of the actor with the uid uid-1, and the name has the actor with the uid uid-3";
    assert_eq!(
        (err.code(), err.message()),
        (Code::FailedPrecondition, later)
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    let retired = Launched {
        state: LaunchState::Retired,
        ..launch
    };
    assert_eq!(f.launch("s1"), retired);
    assert_eq!(f.mark(), None);
}

#[tokio::test]
async fn a_stop_whose_suspend_comes_after_a_change_of_the_actor_reads_it_again() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    // Substrate has a later version of the actor when the suspend comes,
    // and refuses the suspend: it names the version of the read.
    f.fake.before("SuspendActor", |fake| {
        fake.set_actor_state("s1", ActorState::Running);
    });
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
}

#[tokio::test]
async fn a_stop_keeps_the_mark_of_the_stop_before_it_when_the_launch_ends_before_its_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    // A stop whose suspend failed: its mark has the boot of the launch, and
    // the launch is live again.
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.fail_next("SuspendActor", no_connection());
    f.stop("s1").await.unwrap_err();
    assert_eq!(f.launch("s1").state, LaunchState::Launched);
    assert_eq!(f.mark(), pending(target.clone()));
    f.fake.take_calls();

    // After the next stop took the route of the boot, and before its read:
    // the boot ends, and the actor resumes. The change of the launch comes
    // before the state of the read, which Substrate stops no actor in.
    let retired = ended_before_the_next_read(&f, ActorState::Resuming);
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!((err.code(), err.message()), (Code::Aborted, LAUNCH_CHANGED));
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.launch("s1"), retired);
    assert_eq!(f.mark(), pending(target));
}

#[tokio::test]
async fn a_stop_that_ends_at_a_later_launch_withdraws_no_route() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    f.fake.fail_next(
        "SuspendActor",
        Status::aborted("another operation is in progress for this actor"),
    );
    // The stop made the launch `stopping`. Before its second read, the
    // record has a later launch, and the route of the first one is not
    // withdrawn.
    let later = Launched {
        route: "a-later-route".to_string(),
        ..first.clone()
    };
    f.fake.before("SuspendActor", {
        let (registry, later) = (f.driver.registry.clone(), later.clone());
        move |_| drop(registry.put_launch("s1", later).unwrap())
    });
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!((err.code(), err.message()), (Code::Aborted, LAUNCH_CHANGED));
    assert_eq!(f.launch("s1"), later);
    assert!(!f.pooled.withdrawn(&first.route));
}

/// The launch of `s1` ends, as a hook of the fake, and the actor is in
/// `read` after it. The launch as the hook leaves it.
fn end_of_the_launch(
    f: &Fixture,
    read: ActorState,
) -> (impl FnOnce(&FakeControl) + Send + 'static, Launched) {
    let launches = f.pooled.launches.clone();
    let launch = f.launch("s1");
    let route = launch.route.clone();
    let end = move |fake: &FakeControl| {
        launches.retire_launch("s1", &route, "the boot is over");
        fake.set_actor_state("s1", read);
    };
    let retired = Launched {
        state: LaunchState::Retired,
        ..launch
    };
    (end, retired)
}

/// `end_of_the_launch` at the next `GetActor`: after the call took what it
/// saw, and before its read.
fn ended_before_the_next_read(f: &Fixture, read: ActorState) -> Launched {
    let (end, retired) = end_of_the_launch(f, read);
    f.fake.before("GetActor", end);
    retired
}

#[tokio::test]
async fn a_stop_sends_no_suspend_when_the_boot_that_it_saw_ended_before_its_read() {
    for (state, calls) in [
        (ActorState::Suspended, vec!["GetActor s1"]),
        (ActorState::Crashed, vec!["GetActor s1", "RevertActor s1"]),
    ] {
        let f = fixture();
        f.create("s1").await.unwrap();
        f.fake.take_calls();
        let retired = ended_before_the_next_read(&f, state);
        f.stop("s1").await.unwrap();
        assert_eq!(f.fake.take_calls(), calls, "{state:?}");
        assert_eq!(f.launch("s1"), retired, "{state:?}");
        assert_eq!(f.state("s1"), Some(ActorState::Suspended), "{state:?}");
    }
}

#[tokio::test]
async fn a_stop_reverts_again_after_aborted_when_its_boot_ended_at_its_first_write_or_before() {
    // The first write of the stop ends the launch, or another writer ended
    // it before the first read.
    for own in [true, false] {
        let f = fixture();
        f.create("s1").await.unwrap();
        f.fake.take_calls();
        if own {
            f.fake.set_actor_state("s1", ActorState::Crashed);
        } else {
            ended_before_the_next_read(&f, ActorState::Crashed);
        }
        // Another operation holds the actor, and its revert is under way
        // at the second read.
        f.fake.fail_next("RevertActor", held());
        f.fake.before("RevertActor", |fake| {
            fake.set_actor_state("s1", ActorState::Reverting);
        });
        f.stop("s1").await.unwrap();
        assert_eq!(
            f.fake.take_calls(),
            [
                "GetActor s1",
                "RevertActor s1",
                "GetActor s1",
                "RevertActor s1"
            ],
            "{own}"
        );
        assert_eq!(f.state("s1"), Some(ActorState::Suspended), "{own}");
        assert!(f.mark().is_some_and(|stop| stop.confirmed), "{own}");
    }
}

#[tokio::test]
async fn a_stop_that_reads_again_after_aborted_sends_no_suspend_when_its_boot_ended() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    // Another operation suspends the actor, and the launch ends before the
    // second read of the stop.
    f.fake.fail_next(
        "SuspendActor",
        Status::aborted("another operation is in progress for this actor"),
    );
    let suspended = ActorState::Suspended;
    let (end, retired) = end_of_the_launch(&f, suspended);
    f.fake
        .before("SuspendActor", move |fake| fake.before("GetActor", end));
    f.stop("s1").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "SuspendActor s1", "GetActor s1"]
    );
    assert_eq!(f.launch("s1"), retired);
    assert_eq!(f.state("s1"), Some(suspended));
}

#[tokio::test]
async fn a_stop_sends_no_call_when_the_launch_that_it_saw_ended_and_the_actor_runs_again() {
    // Substrate suspended the actor, and a call that is no stop of this
    // driver resumed it or stops it again.
    for state in [
        ActorState::Running,
        ActorState::Suspending,
        ActorState::Reverting,
    ] {
        let f = fixture();
        f.create("s1").await.unwrap();
        f.fake.take_calls();
        let retired = ended_before_the_next_read(&f, state);
        let err = f.stop("s1").await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (Code::Aborted, LAUNCH_CHANGED),
            "{state:?}"
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{state:?}");
        assert_eq!(f.launch("s1"), retired, "{state:?}");
        assert_eq!(f.state("s1"), Some(state), "{state:?}");
    }
}

#[tokio::test]
async fn a_stop_of_a_suspended_actor_whose_launch_is_as_before_its_read_sends_no_call() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.take_calls();
    // An operator's suspend, and no poll of a watch since.
    f.fake.set_actor_state("s1", ActorState::Suspended);
    f.stop("s1").await.unwrap();
    // The actor is stopped: the stop is confirmed, and the boot is over.
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.mark(), confirmed(target));
    assert!(f.is_over(&launch));
}

/// A start of `s1` that the gateway gave up while the pool has the launch
/// of its boot, for 10 s more. The record of that launch, and the task of
/// the agent that asked for it, which gets the generation of a manifest.
async fn a_start_that_ended_before_its_launch(
    f: &Fixture,
) -> (Launched, tokio::task::JoinHandle<Option<String>>) {
    f.stop("s1").await.unwrap();
    let delay = &f.pooled.placement.delay_ms;
    delay.store(10_000, std::sync::atomic::Ordering::Relaxed);
    f.fake.hang_next_resume();
    let second = Duration::from_secs(1);
    let asked = {
        let start = f.start("s1", "generation-2");
        tokio::pin!(start);
        tokio::time::timeout(second, &mut start).await.unwrap_err();
        // The agent of the boot asks, and the pool gets the launch.
        let (launches, tickets) = (f.pooled.launches.clone(), f.tickets.clone());
        let asked = async move { agent(&launches, &tickets, "s1", "uid-1").await };
        let asked = tokio::spawn(asked);
        tokio::time::timeout(second, &mut start).await.unwrap_err();
        asked
    };
    let launch = f.launch("s1");
    assert_eq!(launch.state, LaunchState::Launching);
    f.fake.take_calls();
    (launch, asked)
}

/// The launch of `a_start_that_ended_before_its_launch` came back from the
/// pool, and its agent got no manifest.
async fn came_back(asked: tokio::task::JoinHandle<Option<String>>) {
    let asked = tokio::time::timeout(Duration::from_secs(60), asked).await;
    assert_eq!(asked.expect("the launch came back").unwrap(), None);
}

#[tokio::test(start_paused = true)]
async fn a_stop_whose_read_is_from_before_the_end_of_a_launch_of_no_boot_yet_writes_no_mark() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let (launch, asked) = a_start_that_ended_before_its_launch(&f).await;
    // For Substrate, the resume of that start is under way.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    let read = f.fake.hold_next("GetActor");
    let stop = f.stop("s1");
    tokio::pin!(stop);
    let second = Duration::from_secs(1);
    tokio::time::timeout(second, &mut stop).await.unwrap_err();
    // No mark before the read: the launch can end during it.
    assert_eq!(f.mark(), None);
    // The launch comes back from the pool before the answer of the read.
    came_back(asked).await;
    read.send(()).unwrap();
    let err = stop.await.unwrap_err();
    assert_eq!((err.code(), err.message()), (Code::Aborted, LAUNCH_CHANGED));
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.launch("s1").state, LaunchState::Retired);
    assert!(f.pooled.withdrawn(&launch.route));
    assert_eq!(f.mark(), None);
}

#[tokio::test(start_paused = true)]
async fn a_stop_ends_a_launch_of_no_boot_yet_when_the_name_has_a_later_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let (launch, asked) = a_start_that_ended_before_its_launch(&f).await;
    f.fake
        .add_actor("s1", &template_name(), ActorState::Running);
    let err = f.stop("s1").await.unwrap_err();
    let later = "the sandbox of s1 is of the actor with the uid uid-1, and the name has the actor with the uid uid-3";
    assert_eq!(
        (err.code(), err.message()),
        (Code::FailedPrecondition, later)
    );
    // No call goes to the later actor. The launch is over before the pool
    // answers for it, and no mark names an actor.
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert_eq!(f.launch("s1").state, LaunchState::Retired);
    assert!(f.pooled.withdrawn(&launch.route));
    assert_eq!(f.mark(), None);

    // The launch comes back: no manifest, and the pool stops the instance
    // that it took.
    came_back(asked).await;
    assert!(f.is_over(&launch));
}

#[tokio::test]
async fn a_start_goes_on_when_the_boot_that_it_saw_ended_before_its_read() {
    for (state, before_resume) in [
        (ActorState::Suspended, None),
        (ActorState::Crashed, Some("RevertActor s1")),
    ] {
        let f = fixture();
        f.create("s1").await.unwrap();
        f.fake.take_calls();
        f.take_took();
        let retired = ended_before_the_next_read(&f, state);
        f.start("s1", "generation-2").await.unwrap();
        let calls = ["GetActor s1", "GetActorEgressPolicy s1"].into_iter();
        let calls = calls.chain(before_resume).chain(["ResumeActor s1"]);
        assert_eq!(f.fake.take_calls(), calls.collect::<Vec<_>>(), "{state:?}");
        // The start got its ticket: the agent took its launch.
        let generation = f.took_one("generation-2");
        let live = f.launch("s1");
        assert_eq!(
            (live.state, &live.generation),
            (LaunchState::Launched, &generation),
            "{state:?}"
        );
        assert_ne!(live.route, retired.route);
        assert!(f.admits(&live));
        assert_eq!(f.state("s1"), Some(ActorState::Running), "{state:?}");
    }
}

#[tokio::test]
async fn a_watch_poll_leaves_the_launch_of_an_actor_whose_call_has_its_turn() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    // The list of the poll has the actor suspended, while the stop has its
    // suspend under way.
    let at_poll = Arc::new(Mutex::new(None));
    f.fake.before("SuspendActor", {
        let (launches, registry) = (f.pooled.launches.clone(), f.driver.registry.clone());
        let (seen, at_poll) = (seen_at(&f, &launch.route), at_poll.clone());
        let uid = launch.actor_uid.clone();
        move |_| {
            let listed = crate::launches::tests::actor("s1", &uid, ActorState::Suspended);
            launches.reconcile(&registry.launches(), &[listed]);
            *at_poll.lock().unwrap() = Some(seen());
        }
    });
    f.stop("s1").await.unwrap();
    assert_eq!(
        *at_poll.lock().unwrap(),
        Some((LaunchState::Stopping, false))
    );
    assert_eq!(f.launch("s1").state, LaunchState::Retired);
}

#[tokio::test]
async fn stopping_refuses_a_launch_that_began_after_the_read_of_its_call() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    let launches = &f.pooled.launches;
    // A start took what it saw, read the actor, and got its ticket.
    let (seen, uid) = (launches.seen("s1"), &first.actor_uid);
    let read = crate::launches::tests::actor("s1", uid, ActorState::Running);
    let still = || launches.since("s1", &seen, &read) != Since::Changed;
    let launch = launch_of("s1", "generation-2");
    let _start = f.tickets.put("s1", uid, launch, still).unwrap();
    // A launch of the name begins before the start stops the boot.
    let later = Launched {
        route: "a-later-route".to_string(),
        ..first
    };
    f.driver.registry.put_launch("s1", later.clone()).unwrap();
    let err = f.driver.stopping("s1", &read, &seen).err().unwrap();
    assert_eq!((err.code(), err.message()), (Code::Aborted, LAUNCH_CHANGED));
    assert_eq!(f.launch("s1"), later);
}
