// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The verdict of the supervisor pool about a boot, and the suspend that
//! the driver owes for it.

use super::*;
use crate::supervision::SUPERVISOR_FAILED;

/// The watcher of a boot reads its instance at each second after the
/// launch. This is after the second reading, and before the third one.
const TWO_READINGS: Duration = Duration::from_millis(2500);
const SECOND: Duration = Duration::from_secs(1);

/// The instance of the boot of `launch` failed, and its watcher read that
/// two times.
async fn fails(f: &Fixture, launch: &Launched) {
    let failed = SandboxInstancePhaseReport::Failed {
        error: "ended".to_string(),
    };
    f.pooled.report(launch, failed);
    tokio::time::sleep(TWO_READINGS).await;
}

/// The cause that the registry has for `s1`.
fn cause(f: &Fixture) -> Option<Failed> {
    f.driver.registry.view("s1").unwrap().failed
}

/// What the driver owes for the cause of `s1`.
fn owes(f: &Fixture) -> Option<Owed> {
    cause(f).unwrap().owes
}

/// The record of `s1` as a verdict leaves it when the driver ends before
/// its first call: the boot is over, and the driver owes its suspend.
fn fenced(f: &Fixture) -> Launched {
    let fenced = |view: &View| {
        let launch = view.launch.clone()?;
        Some(View {
            failed: Some(Failed {
                owes: Some(Owed::Suspend),
                ..Failed::of(&launch, SUPERVISOR_FAILED.to_string())
            }),
            launch: Some(Launched {
                state: LaunchState::Retired,
                ..launch
            }),
            ..view.clone()
        })
    };
    let view = f.driver.registry.change("s1", fenced);
    view.unwrap().unwrap().launch.unwrap()
}

/// `fenced`, for a driver that owes the revert of the boot.
fn owes_revert(f: &Fixture) {
    fenced(f);
    let reverts = |view: &View| {
        let failed = view.failed.clone()?;
        Some(View {
            failed: Some(Failed {
                owes: Some(Owed::Revert),
                ..failed
            }),
            ..view.clone()
        })
    };
    f.driver.registry.change("s1", reverts).unwrap().unwrap();
}

const CALLS: [&str; 2] = ["GetActor s1", "SuspendActor s1"];

#[tokio::test(start_paused = true)]
async fn a_verdict_ends_the_boot_and_the_driver_suspends_its_actor() {
    let f = fixture();
    let began = tokio::time::Instant::now();
    f.create("s1").await.unwrap();
    assert_eq!(began.elapsed(), Duration::ZERO);
    let launch = f.launch("s1");
    let boot = f.fake.activation("s1");
    let mut notices = f.pooled.notices.subscribe();
    f.fake.take_calls();
    // What the registry and the pool have when the driver suspends.
    let at_suspend = Arc::new(Mutex::new(None));
    f.fake.before("SuspendActor", {
        let (seen, at_suspend) = (seen_at(&f, &launch.route), at_suspend.clone());
        move |_| *at_suspend.lock().unwrap() = Some(seen())
    });
    fails(&f, &launch).await;
    assert_eq!(
        *at_suspend.lock().unwrap(),
        Some((LaunchState::Retired, true))
    );
    assert_eq!(f.fake.take_calls(), CALLS);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert!(f.is_over(&launch));
    // The cause names the boot, and the driver owes nothing for it.
    let failed = Failed::of(&launch, SUPERVISOR_FAILED.to_string());
    assert_eq!(failed.activation, Some(boot));
    assert_eq!(cause(&f), Some(failed));
    let Ok(Notice::Platform(of)) = notices.try_recv() else {
        panic!("a platform event");
    };
    assert_eq!(of.event.unwrap().reason, "SupervisorFailed");
    assert!(notices.try_recv().is_err());
    // The sandbox shows its cause, and is not Stopped, until a stop.
    let row = ["Ready", "False", "SupervisorFailed"];
    assert_eq!(rows(&f.get("s1").await), [row]);
    f.fake.take_calls();
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(f.fake.take_calls(), [""; 0]);
    f.stop("s1").await.unwrap();
    stopped_with(&f.get("s1").await, SUPERVISOR_FAILED);
}

#[tokio::test(start_paused = true)]
async fn the_suspend_of_a_failed_boot_goes_again_after_a_wait_that_doubles() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    f.fake.fail_next("SuspendActor", no_connection());
    f.fake.fail_next("SuspendActor", no_connection());
    fails(&f, &launch).await;
    // The boot is over for the front and the pool, and the actor runs.
    assert_eq!(f.fake.take_calls(), CALLS);
    assert!(f.is_over(&launch));
    assert_eq!(owes(&f), Some(Owed::Suspend));
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    let row = ["Ready", "False", "SupervisorFailed"];
    assert_eq!(rows(&f.get("s1").await), [row]);
    f.fake.take_calls();
    // 1 s after the first try, and 2 s after the second one.
    tokio::time::sleep(SECOND).await;
    assert_eq!(f.fake.take_calls(), CALLS);
    assert_eq!(owes(&f), Some(Owed::Suspend));
    tokio::time::sleep(SECOND).await;
    assert_eq!(f.fake.take_calls(), [""; 0]);
    tokio::time::sleep(SECOND).await;
    assert_eq!(f.fake.take_calls(), CALLS);
    assert_eq!(owes(&f), None);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(f.fake.take_calls(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_read_that_names_no_activation_sends_no_suspend_and_the_debt_stays() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let boot = f.fake.activation("s1");
    no_activation(&f.fake);
    f.fake.take_calls();
    fails(&f, &launch).await;
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(owes(&f), Some(Owed::Suspend));
    // The tries after 1, 2, 4, 8, 16 and 32 s, and then each 60 s.
    tokio::time::sleep(Duration::from_secs(188)).await;
    assert_eq!(f.fake.take_calls(), ["GetActor s1"; 8]);
    assert_eq!(owes(&f), Some(Owed::Suspend));
    assert_eq!(f.state("s1"), Some(ActorState::Running));

    // A read names the boot of the cause: the suspend goes.
    f.fake.edit_actor("s1", |actor| {
        actor.status.as_mut().unwrap().worker_assignment = Some(ateapi::WorkerAssignment {
            actor_activation_uid: boot,
            ..Default::default()
        });
    });
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(f.fake.take_calls(), CALLS);
    assert_eq!(owes(&f), None);
}

#[tokio::test(start_paused = true)]
async fn a_read_that_shows_the_boot_over_ends_the_debt_with_no_call() {
    type Edit = fn(&FakeControl);
    let edits: [(&str, Edit); 6] = [
        ("suspended", |fake| {
            fake.set_actor_state("s1", ActorState::Suspended);
        }),
        ("crashed", |fake| {
            fake.set_actor_state("s1", ActorState::Crashed);
        }),
        ("a later boot", |fake| {
            a_later_boot(fake);
        }),
        ("a later actor", |fake| with_uid(fake, "uid-2")),
        ("no version", no_version),
        ("no uid", |fake| with_uid(fake, "")),
    ];
    for (case, edit) in edits {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        edit(&f.fake);
        f.fake.take_calls();
        fails(&f, &launch).await;
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{case}");
        assert!(f.is_over(&launch), "{case}");
        // A read with no version aims no call, and one with no uid
        // proves nothing.
        let stays = case.starts_with("no ").then_some(Owed::Suspend);
        assert_eq!(owes(&f), stays, "{case}");
        tokio::time::sleep(Duration::from_millis(600)).await;
        let again = if stays.is_some() { 1 } else { 0 };
        assert_eq!(f.fake.take_calls().len(), again, "{case}");
    }

    // Substrate has no actor of the name.
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.fail_next("GetActor", Status::not_found("no actor"));
    fails(&f, &launch).await;
    assert_eq!(owes(&f), None);
    // A read that fails says nothing.
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.fail_next("GetActor", no_connection());
    fails(&f, &launch).await;
    assert_eq!(owes(&f), Some(Owed::Suspend));
}

#[tokio::test(start_paused = true)]
async fn after_aborted_the_suspend_of_a_failed_boot_reads_and_goes_one_more_time() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    f.fake.fail_next("SuspendActor", held());
    fails(&f, &launch).await;
    let twice = [CALLS, CALLS].concat();
    assert_eq!(f.fake.take_calls(), twice);
    assert_eq!(owes(&f), None);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));

    // ABORTED two times: the try ends, and the next one is after the wait.
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    f.fake.fail_next("SuspendActor", held());
    f.fake.fail_next("SuspendActor", held());
    fails(&f, &launch).await;
    assert_eq!(f.fake.take_calls(), twice);
    assert_eq!(owes(&f), Some(Owed::Suspend));
    tokio::time::sleep(SECOND).await;
    assert_eq!(f.fake.take_calls(), CALLS);
    assert_eq!(owes(&f), None);
}

#[tokio::test(start_paused = true)]
async fn a_driver_that_starts_again_suspends_the_boot_that_it_owes() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = fenced(&f);
    let again = f.again().await;
    assert!(again.pooled.withdrawn(&launch.route));
    f.fake.take_calls();
    tokio::time::sleep(SECOND * 3 / 2).await;
    assert_eq!(f.fake.take_calls(), CALLS);
    assert_eq!(owes(&again), None);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(f.fake.take_calls(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_driver_that_starts_again_reverts_the_boot_that_it_owes() {
    let f = fixture();
    f.create("s1").await.unwrap();
    owes_revert(&f);
    let again = f.again().await;
    f.fake.take_calls();
    tokio::time::sleep(SECOND * 3 / 2).await;
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "RevertActor s1"]);
    assert_eq!(owes(&again), None);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(f.fake.take_calls(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn the_revert_that_the_driver_owes_goes_to_an_actor_that_runs_or_reverts() {
    let f = fixture();
    f.create("s1").await.unwrap();
    owes_revert(&f);
    // Substrate reverts no actor that suspends: the read sends nothing.
    f.fake.set_actor_state("s1", ActorState::Suspending);
    let again = f.again().await;
    f.fake.take_calls();
    tokio::time::sleep(SECOND * 3 / 2).await;
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(owes(&again), Some(Owed::Revert));
    f.fake.set_actor_state("s1", ActorState::Reverting);
    tokio::time::sleep(SECOND * 2).await;
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "RevertActor s1"]);
    assert_eq!(owes(&again), None);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test(start_paused = true)]
async fn the_suspend_of_a_failed_boot_waits_while_it_is_not_due() {
    // A pending stop on the revert path, and a launch of another boot
    // than the one of the cause.
    let reverts = |view: &View| {
        let target = Target::Revert(view.failed.as_ref()?.activation.clone());
        Some(View {
            stop: pending(target),
            ..view.clone()
        })
    };
    let another = |view: &View| {
        let launch = view.launch.clone()?;
        Some(View {
            launch: Some(Launched {
                generation: "generation-0".to_string(),
                ..launch
            }),
            ..view.clone()
        })
    };
    type Change = fn(&View) -> Option<View>;
    let cases: [(&str, Change, Change); 2] = [
        ("a stop that reverts", reverts, |view| {
            Some(View {
                stop: None,
                ..view.clone()
            })
        }),
        ("another launch", another, |view| {
            let launch = view.launch.clone()?;
            let generation = view.failed.as_ref()?.generation.clone();
            Some(View {
                launch: Some(Launched {
                    generation,
                    ..launch
                }),
                ..view.clone()
            })
        }),
    ];
    for (case, not_due, due) in cases {
        let f = fixture();
        f.create("s1").await.unwrap();
        fenced(&f);
        f.driver.registry.change("s1", not_due).unwrap().unwrap();
        let again = f.again().await;
        f.fake.take_calls();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(f.fake.take_calls(), [""; 0], "{case}");
        assert_eq!(owes(&again), Some(Owed::Suspend), "{case}");
        // The debt is due again: the next try sends the suspend.
        again.driver.registry.change("s1", due).unwrap().unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(f.fake.take_calls(), CALLS, "{case}");
        assert_eq!(owes(&again), None, "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_explicit_stop_that_is_confirmed_ends_the_suspend_that_the_driver_owes() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let target = Target::Boot(f.fake.activation("s1"));
    f.fake.fail_next("SuspendActor", no_connection());
    fails(&f, &launch).await;
    assert_eq!(owes(&f), Some(Owed::Suspend));
    f.fake.take_calls();
    // The stop of the gateway suspends the boot of the cause.
    f.stop("s1").await.unwrap();
    assert_eq!(f.fake.take_calls(), CALLS);
    assert_eq!(f.mark(), confirmed(target));
    assert_eq!(owes(&f), None);
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(f.fake.take_calls(), [""; 0]);
    stopped_with(&f.get("s1").await, SUPERVISOR_FAILED);
}

#[tokio::test]
async fn the_mark_of_an_explicit_stop_ends_the_revert_that_the_driver_owes() {
    let f = fixture();
    f.create("s1").await.unwrap();
    owes_revert(&f);
    // The stop has its mark before its first read, which fails.
    f.fake.fail_next("GetActor", no_connection());
    f.stop("s1").await.unwrap_err();
    assert_eq!(f.mark(), pending(Target::Boot(f.fake.activation("s1"))));
    assert_eq!(owes(&f), None);
}

#[tokio::test(start_paused = true)]
async fn a_verdict_that_the_registry_does_not_write_changes_nothing_until_the_next_reading() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let mut notices = f.pooled.notices.subscribe();
    f.fake.take_calls();
    let blocked = f._dir.path().join("sandboxes/s1.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    fails(&f, &launch).await;
    assert_eq!(f.fake.take_calls(), [""; 0]);
    assert_eq!(f.launch("s1"), launch);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
    assert_eq!(cause(&f), None);
    assert!(notices.try_recv().is_err());

    // The watcher writes the verdict at its next reading.
    std::fs::remove_dir(blocked).unwrap();
    tokio::time::sleep(SECOND).await;
    assert!(f.is_over(&launch));
    assert_eq!(f.fake.take_calls(), CALLS);
    assert!(matches!(notices.try_recv(), Ok(Notice::Platform(_))));
    assert!(notices.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn an_absence_from_before_a_wait_for_the_turn_counts_no_more() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    let hosted = |hosted: bool| {
        f.pooled.edit_view(|view| {
            if hosted {
                view.expired.remove(&launch.route);
            } else {
                view.expired.insert(launch.route.clone());
            }
        });
    };
    // A call of the actor has its turn while no member hosts the instance
    // for longer than the limit. A member hosts it again before the call
    // ends.
    let turn = f.pooled.launches.turn("s1").await;
    f.pooled
        .report(&launch, SandboxInstancePhaseReport::Supervising);
    hosted(false);
    tokio::time::sleep(Duration::from_secs(33)).await;
    hosted(true);
    drop(turn);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(f.launch("s1"), launch);
    assert_eq!(f.fake.take_calls(), [""; 0]);

    // One reading of a new absence is no verdict.
    hosted(false);
    tokio::time::sleep(SECOND).await;
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert_eq!(f.launch("s1"), launch);
    assert!(!f.pooled.withdrawn(&launch.route));
    assert_eq!(f.fake.take_calls(), [""; 0]);
    // An absence of the limit is one.
    tokio::time::sleep(Duration::from_secs(28)).await;
    assert_eq!(f.launch("s1"), launch);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(f.is_over(&launch));
    assert_eq!(f.fake.take_calls(), CALLS);
}

#[tokio::test(start_paused = true)]
async fn the_cause_and_the_suspend_of_a_later_boot_take_the_place_of_the_ones_before() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    fails(&f, &first).await;
    assert_eq!(cause(&f).unwrap().route, first.route);
    // The start after the failure, whose boot fails too.
    f.start("s1", "generation-2").await.unwrap();
    let second = f.launch("s1");
    let boot = f.fake.activation("s1");
    assert_eq!(cause(&f), None);
    assert!(has(&f.get("s1").await, "Ready", "True"));
    f.fake.take_calls();
    fails(&f, &second).await;
    assert_eq!(f.fake.take_calls(), CALLS);
    assert!(f.is_over(&second));
    let failed = Failed::of(&second, SUPERVISOR_FAILED.to_string());
    assert_eq!(failed.activation, Some(boot));
    assert_eq!(cause(&f), Some(failed));
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(f.fake.take_calls(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn an_actor_that_runs_with_no_launch_of_its_boot_is_not_ready() {
    let f = fixture();
    f.create("s1").await.unwrap();
    assert!(has(&f.get("s1").await, "Ready", "True"));
    // A driver that ended during a start: the pool did not answer.
    let launching = |view: &View| {
        let launch = view.launch.clone()?;
        Some(View {
            launch: Some(Launched {
                state: LaunchState::Launching,
                ..launch
            }),
            ..view.clone()
        })
    };
    f.driver.registry.change("s1", launching).unwrap().unwrap();
    let again = f.again().await;
    assert_eq!(again.launch("s1").state, LaunchState::Retired);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    let row = ["Ready", "False", "NoLaunch"];
    assert_eq!(rows(&again.get("s1").await), [row]);
    // A start gets no ticket before the driver read the actor of that
    // launch (`Launches::end_resume`). The read shows the actor running.
    let early = again.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(early.code(), Code::Unavailable, "{early}");
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(!again.launch("s1").cut_resume);
    // The start after it runs a boot with a launch.
    again.start("s1", "generation-2").await.unwrap();
    assert!(has(&again.get("s1").await, "Ready", "True"));
}

const CHILD_ENDED: &str = "the sandbox container: the child ended";

#[tokio::test(start_paused = true)]
async fn a_report_of_an_agent_ends_the_boot_that_runs_and_the_driver_suspends_its_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let about = Some(launch.generation.as_str());
    f.fake.take_calls();
    // A call of the actor has its turn: the boot ends before the answer
    // to the agent, with no turn.
    let turn = f.pooled.launches.turn("s1").await;
    let first = reported(&f.pooled.launches, about, CHILD_ENDED);
    assert_eq!(first, Reported::First);
    assert!(f.is_over(&launch));
    let failed = Failed {
        source: Source::Agent,
        owes: Some(Owed::Suspend),
        ..Failed::of(&launch, CHILD_ENDED.to_string())
    };
    assert_eq!(cause(&f), Some(failed));
    // A task suspends the actor after that call, and no call reverts it.
    tokio::time::sleep(SECOND).await;
    assert_eq!(f.fake.take_calls(), [""; 0]);
    drop(turn);
    f.fake
        .fail_next("SuspendActor", Status::unavailable("no connection"));
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(f.fake.take_calls(), CALLS);
    assert_eq!(owes(&f), Some(Owed::Suspend));
    tokio::time::sleep(SECOND).await;
    assert_eq!(f.fake.take_calls(), CALLS);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(owes(&f), None);

    // The agent says it again, also to a driver that started again: the
    // registry knows the report of that generation.
    for f in [f.again().await, f] {
        let launches = &f.pooled.launches;
        assert_eq!(reported(launches, about, "a later text"), Reported::Known);
        let other = reported(launches, Some("another generation"), CHILD_ENDED);
        assert_eq!(other, Reported::NoBoot);
        assert_eq!(cause(&f).unwrap().text, CHILD_ENDED);
    }
}

#[tokio::test(start_paused = true)]
async fn a_report_that_the_registry_does_not_write_changes_nothing_and_comes_again() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    let about = Some(launch.generation.as_str());
    f.fake.take_calls();
    let blocked = f._dir.path().join("sandboxes/s1.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    let unkept = reported(&f.pooled.launches, about, CHILD_ENDED);
    assert_eq!(unkept, Reported::Unkept);
    tokio::time::sleep(SECOND).await;
    assert_eq!(f.launch("s1"), launch);
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
    assert_eq!(cause(&f), None);
    assert_eq!(f.fake.take_calls(), [""; 0]);

    std::fs::remove_dir(blocked).unwrap();
    let first = reported(&f.pooled.launches, about, CHILD_ENDED);
    assert_eq!(first, Reported::First);
    assert!(f.is_over(&launch));
}

#[tokio::test(start_paused = true)]
async fn a_report_of_no_boot_that_runs_changes_nothing() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    let keep = |uid: &str, generation: &str| {
        let cause = Cause::Boot(generation);
        f.pooled.launches.keep("s1", uid, cause, CHILD_ENDED)
    };
    // Another generation, and another actor of the name.
    assert_eq!(keep("uid-1", "another generation"), Reported::NoBoot);
    assert_eq!(keep("uid-2", &launch.generation), Reported::NoBoot);
    assert_eq!(f.launch("s1"), launch);
    // A launch whose boot did not begin.
    let launching = Launched {
        state: LaunchState::Launching,
        ..launch.clone()
    };
    f.driver
        .registry
        .put_launch("s1", launching.clone())
        .unwrap();
    assert_eq!(keep("uid-1", &launch.generation), Reported::NoBoot);
    assert_eq!(f.launch("s1"), launching);
    tokio::time::sleep(SECOND).await;
    assert_eq!(cause(&f), None);
    assert!(!f.pooled.withdrawn(&launch.route));
    assert_eq!(f.fake.take_calls(), [""; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_boot_beside_the_cause_of_a_later_start_ends_and_that_cause_stays() {
    for path in ["the watcher that runs", "recover", "a report"] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        let about = Some(launch.generation.as_str());
        // A later start of the actor failed with no launch of its own:
        // the entry has its cause, and the boot before it runs still.
        let later = Failed {
            route: "a-later-route".to_string(),
            generation: "a-later-generation".to_string(),
            activation: None,
            ..Failed::of(&launch, "no room".to_string())
        };
        let slot = |failed: &Failed| {
            let failed = Some(failed.clone());
            let slot = move |view: &View| {
                Some(View {
                    failed: failed.clone(),
                    ..view.clone()
                })
            };
            f.driver.registry.change("s1", slot).unwrap();
        };
        if path == "recover" {
            // No watcher reads the boot, as in a driver that started
            // again: the one of this process ends at the cause of its
            // boot, and `recover` starts one beside the later cause.
            slot(&Failed::of(&launch, SUPERVISOR_FAILED.to_string()));
            tokio::time::sleep(TWO_READINGS).await;
            slot(&later);
            f.pooled.launches.recover();
        } else {
            slot(&later);
        }
        f.fake.take_calls();

        if path == "a report" {
            let reported = reported(&f.pooled.launches, about, CHILD_ENDED);
            assert_eq!(reported, Reported::NoBoot, "{path}");
        } else {
            fails(&f, &launch).await;
        }
        assert!(f.is_over(&launch), "{path}");
        // The cause of the later start is as it was, and no call suspends
        // the actor.
        tokio::time::sleep(SECOND).await;
        assert_eq!(cause(&f), Some(later.clone()), "{path}");
        assert_eq!(f.fake.take_calls(), [""; 0], "{path}");

        // The agent of the boot reports to a driver that started again.
        let f = f.again().await;
        f.fake.take_calls();
        let reported = reported(&f.pooled.launches, about, CHILD_ENDED);
        assert_eq!(reported, Reported::NoBoot, "{path}");
        tokio::time::sleep(SECOND).await;
        assert_eq!(cause(&f), Some(later), "{path}");
        assert_eq!(f.fake.take_calls(), [""; 0], "{path}");
    }
}
