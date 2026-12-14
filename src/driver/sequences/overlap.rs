// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Calls of one sandbox that overlap: a call acts only on the boot that it saw before its read.

use super::*;

/// `call` with a read from before `then`: the first `GetActor` has its
/// answer, and the driver gets it after `then`. What both ended with. The
/// fake has the calls after `then` only.
async fn with_a_read_from_before<T, U>(
    f: &Fixture,
    call: impl Future<Output = T>,
    then: impl Future<Output = U>,
) -> (T, U) {
    let read = f.fake.hold_next("GetActor");
    tokio::join!(biased; call, async {
        let then = then.await;
        f.fake.take_calls();
        drop(read);
        then
    })
}

const CHILD_ENDED: &str = "the child ended";

/// An agent of the boot of `live` says that its child ended.
fn child_ended(f: &Fixture, live: Launched) -> Launched {
    let (uid, about) = (&live.actor_uid, Some(live.generation.as_str()));
    let reported = f.tickets.report("s1", uid, about, CHILD_ENDED.to_string());
    assert_eq!(reported, Reported::First);
    live
}

/// A delete and a create of `s1`, and a report of an agent of the new boot.
/// The launch of the create.
async fn created_again(f: &Fixture) -> Launched {
    assert!(f.delete("s1").await.unwrap());
    f.create("s1").await.unwrap();
    child_ended(f, f.launch("s1"))
}

const LAUNCH_CHANGED: &str = "a launch of actor s1 began or ended during this call";

/// The driver refused a call: `ended`. The launch `live` is as before the
/// call, the front gets its route, and the report of its agent stays: no
/// start got a ticket.
fn refused_and_left(f: &Fixture, ended: Result<(), Status>, live: &Launched) {
    let err = ended.unwrap_err();
    assert_eq!((err.code(), err.message()), (Code::Aborted, LAUNCH_CHANGED));
    assert_eq!(live.state, LaunchState::Launched);
    assert_eq!(f.launch("s1"), *live);
    assert!(f.admits(live) && !f.pooled.withdrawn(&live.route));
    let report = f.tickets.failed("s1", &live.actor_uid);
    assert_eq!(report.as_deref(), Some(CHILD_ENDED));
}

#[tokio::test]
async fn a_stop_ends_no_launch_that_began_after_its_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let (stopped, live) = with_a_read_from_before(&f, f.stop("s1"), created_again(&f)).await;
    refused_and_left(&f, stopped, &live);
    assert!(f.fake.take_calls().is_empty());
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_start_ends_no_launch_that_began_after_its_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let start = f.start("s1", "generation-2");
    let (started, live) = with_a_read_from_before(&f, start, created_again(&f)).await;
    refused_and_left(&f, started, &live);
    // No call for the actor.
    assert_eq!(f.fake.take_calls(), ["GetActorEgressPolicy s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_create_again_ends_no_launch_that_began_after_its_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let (created, live) = with_a_read_from_before(&f, f.create("s1"), created_again(&f)).await;
    refused_and_left(&f, created, &live);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_start_ends_no_launch_of_a_start_that_ended_after_its_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The first start reads a suspended actor. The second one begins and
    // ends before the first one goes on.
    let second = async {
        f.start("s1", "generation-2").await.unwrap();
        child_ended(&f, f.launch("s1"))
    };
    let first = f.start("s1", "generation-3");
    let (started, live) = with_a_read_from_before(&f, first, second).await;
    refused_and_left(&f, started, &live);
    assert_eq!(f.fake.take_calls(), ["GetActorEgressPolicy s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_start_with_a_read_from_before_a_boot_gets_no_ticket_and_leaves_its_report() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // A resume of the actor is under way at the read of the first start,
    // which calls no stop for it.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    let second = async {
        f.start("s1", "generation-2").await.unwrap();
        child_ended(&f, f.launch("s1"))
    };
    let first = f.start("s1", "generation-3");
    let (started, live) = with_a_read_from_before(&f, first, second).await;
    refused_and_left(&f, started, &live);
    assert_eq!(f.fake.take_calls(), ["GetActorEgressPolicy s1"]);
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
    let err = f.stop("s1").await.unwrap_err();
    assert_eq!((err.code(), err.message()), (Code::Aborted, LAUNCH_CHANGED));
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    let retired = Launched {
        state: LaunchState::Retired,
        ..launch
    };
    assert_eq!(f.launch("s1"), retired);
}

#[tokio::test]
async fn a_start_gets_no_ticket_when_a_launch_began_and_ended_after_its_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The first start reads a suspended actor whose launch is retired.
    // Before it goes on, the name gets a later actor, and the boot of that
    // one begins and ends: the launch of the name is retired again.
    let then = async {
        let live = created_again(&f).await;
        f.stop("s1").await.unwrap();
        live
    };
    let first = f.start("s1", "generation-3");
    let (started, live) = with_a_read_from_before(&f, first, then).await;
    let err = started.unwrap_err();
    assert_eq!((err.code(), err.message()), (Code::Aborted, LAUNCH_CHANGED));
    assert_eq!(f.fake.take_calls(), ["GetActorEgressPolicy s1"]);
    let report = f.tickets.failed("s1", &live.actor_uid);
    assert_eq!(report.as_deref(), Some(CHILD_ENDED));
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn a_stop_that_reads_again_after_aborted_sends_no_call_to_the_boot_of_a_later_start() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    f.fake.fail_next(
        "SuspendActor",
        Status::aborted("another operation is in progress for this actor"),
    );
    // The second read of the stop has its answer, and the stop gets it
    // after a start of the sandbox: the same actor runs, on a later launch.
    let read = Arc::new(Mutex::new(None));
    f.fake.before("SuspendActor", {
        let read = read.clone();
        move |fake| *read.lock().unwrap() = Some(fake.hold_next("GetActor"))
    });
    let start = async {
        let of_stop = f.fake.take_calls();
        f.start("s1", "generation-2").await.unwrap();
        let live = child_ended(&f, f.launch("s1"));
        f.fake.take_calls();
        drop(read.lock().unwrap().take());
        (of_stop, live)
    };
    let (stopped, (of_stop, live)) = tokio::join!(biased; f.stop("s1"), start);
    assert_eq!(of_stop, ["GetActor s1", "SuspendActor s1", "GetActor s1"]);
    assert_eq!(live.actor_uid, "uid-1");
    refused_and_left(&f, stopped, &live);
    assert!(f.fake.take_calls().is_empty());
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_stop_whose_suspend_comes_after_a_start_of_the_sandbox_ends_no_boot() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    // The gateway sends the stop again. Its SuspendActor is on its way
    // while a start of the sandbox runs to its end.
    let on_its_way = f.fake.hold_next("SuspendActor");
    let start = async {
        f.start("s1", "generation-2").await.unwrap();
        let live = child_ended(&f, f.launch("s1"));
        drop(on_its_way);
        live
    };
    let (stopped, live) = tokio::join!(biased; f.stop("s1"), start);
    // Substrate refused the suspend: it names the version of the read.
    refused_and_left(&f, stopped, &live);
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "SuspendActor s1",
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "GetActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_stop_whose_suspend_comes_after_a_later_stop_and_start_ends_no_boot() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    // The stop read the actor while it ran. Its SuspendActor is on its way
    // while another stop and a start of the sandbox run to their end.
    let on_its_way = f.fake.hold_next("SuspendActor");
    let then = async {
        f.stop("s1").await.unwrap();
        f.start("s1", "generation-2").await.unwrap();
        let live = child_ended(&f, f.launch("s1"));
        drop(on_its_way);
        live
    };
    let (stopped, live) = tokio::join!(biased; f.stop("s1"), then);
    refused_and_left(&f, stopped, &live);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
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

/// The watch poll of the driver ends the launch of `s1`, as a hook of the
/// fake: the list of the poll has the actor in `listed`. The actor is in
/// `read` after it. The launch as the poll leaves it.
fn poll_that_ends_the_launch(
    f: &Fixture,
    listed: ActorState,
    read: ActorState,
) -> (impl FnOnce(&FakeControl) + Send + 'static, Launched) {
    let (launches, registry) = (f.pooled.launches.clone(), f.driver.registry.clone());
    let launch = f.launch("s1");
    let uid = launch.actor_uid.clone();
    let poll = move |fake: &FakeControl| {
        let listed = crate::launches::tests::actor("s1", &uid, listed);
        launches.reconcile(&registry.launches(), &[listed]);
        fake.set_actor_state("s1", read);
    };
    let retired = Launched {
        state: LaunchState::Retired,
        ..launch
    };
    (poll, retired)
}

/// `poll_that_ends_the_launch` at the next `GetActor`: after the call took
/// what it saw, and before its read.
fn ended_before_the_next_read(f: &Fixture, listed: ActorState, read: ActorState) -> Launched {
    let (poll, retired) = poll_that_ends_the_launch(f, listed, read);
    f.fake.before("GetActor", poll);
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
        let retired = ended_before_the_next_read(&f, state, state);
        f.stop("s1").await.unwrap();
        assert_eq!(f.fake.take_calls(), calls, "{state:?}");
        assert_eq!(f.launch("s1"), retired, "{state:?}");
        assert_eq!(f.state("s1"), Some(ActorState::Suspended), "{state:?}");
    }
}

#[tokio::test]
async fn a_stop_that_reads_again_after_aborted_sends_no_suspend_when_its_boot_ended() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    // Another operation suspends the actor, and the watch poll ends the
    // launch before the second read of the stop.
    f.fake.fail_next(
        "SuspendActor",
        Status::aborted("another operation is in progress for this actor"),
    );
    let suspended = ActorState::Suspended;
    let (poll, retired) = poll_that_ends_the_launch(&f, suspended, suspended);
    f.fake
        .before("SuspendActor", move |fake| fake.before("GetActor", poll));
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
        let retired = ended_before_the_next_read(&f, ActorState::Suspended, state);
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
async fn a_stop_suspends_a_suspended_actor_whose_launch_is_as_before_its_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    // An operator's suspend, and no poll of a watch since.
    f.fake.set_actor_state("s1", ActorState::Suspended);
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
    assert_eq!(f.launch("s1").state, LaunchState::Retired);
    assert!(f.pooled.withdrawn(&launch.route));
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
        let retired = ended_before_the_next_read(&f, state, state);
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

type Stopped = Result<(), Status>;
type Stopping = std::pin::Pin<Box<dyn Future<Output = Stopped> + Send>>;

/// A stop of `s1` that a hook of the fake can poll.
fn stop_of(f: &Fixture) -> Stopping {
    let driver = f.driver.clone();
    Box::pin(async move {
        let request = StopSandboxRequest {
            sandbox_id: "s1".to_string(),
            ..Default::default()
        };
        driver.stop_sandbox(Request::new(request)).await.map(drop)
    })
}

/// The stop goes on until it waits or ends. What it ended with.
fn goes_on(stop: &mut Stopping) -> Option<Stopped> {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match stop.as_mut().poll(&mut context) {
        std::task::Poll::Ready(ended) => Some(ended),
        std::task::Poll::Pending => None,
    }
}

#[tokio::test]
async fn a_stop_that_a_start_overtakes_sends_no_call_and_leaves_the_launch_of_the_start() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    // Substrate suspended the actor, and no poll of a watch since.
    f.fake.set_actor_state("s1", ActorState::Suspended);
    f.fake.take_calls();
    f.take_took();
    // The stop took the launch that it saw, and waits with its read.
    let read = f.fake.hold_next("GetActor");
    let mut stop = stop_of(&f);
    assert!(goes_on(&mut stop).is_none());
    // The stop goes on at the ResumeActor of a start: the start ended the
    // launch and holds its ticket, and no agent asked yet.
    let stopped = Arc::new(Mutex::new(None));
    f.fake.before("ResumeActor", {
        let (stopped, at) = (stopped.clone(), seen_at(&f, &first.route));
        move |_| {
            assert_eq!(at(), (LaunchState::Retired, true));
            drop(read);
            *stopped.lock().unwrap() = goes_on(&mut stop);
        }
    });
    f.start("s1", "generation-2").await.unwrap();
    let stopped = stopped.lock().unwrap().take();
    assert!(matches!(stopped, Some(Ok(()))), "{stopped:?}");
    // The first call is the read of the stop, and the others are of the
    // start.
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1"
        ]
    );
    let generation = f.took_one("generation-2");
    let live = f.launch("s1");
    assert_eq!(
        (live.state, &live.generation),
        (LaunchState::Launched, &generation)
    );
    assert!(f.admits(&live));
    assert_eq!(f.state("s1"), Some(ActorState::Running));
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
