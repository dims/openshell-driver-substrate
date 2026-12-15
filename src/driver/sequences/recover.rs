// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What a driver that starts again does with its records.

use super::*;

#[tokio::test]
async fn reap_orphans_drops_the_entry_of_an_actor_that_is_gone() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.create("s2").await.unwrap();
    let (kept, gone) = (f.launch("s1"), f.launch("s2"));
    // s2 goes away with no delete through the driver.
    substrate::ActorWriter::delete_actor(
        &*f.fake,
        ateapi::DeleteActorRequest {
            actor: Some(ateapi::ObjectRef {
                atespace: config().substrate.atespace,
                name: "s2".to_string(),
            }),
            options: None,
        },
    )
    .await
    .unwrap();

    assert_eq!(f.driver.reap_orphans(&f.live().await).unwrap(), 1);
    let names = f.driver.registry.names();
    assert_eq!(names.keys().collect::<Vec<_>>(), ["s1"]);
    // The pool ends the instance of the actor that is gone.
    assert!(f.pooled.withdrawn(&gone.route) && !f.pooled.withdrawn(&kept.route));
}

/// `Fixture::again`: its pool and its driver.
async fn started_again(f: &Fixture) -> (Pooled, SubstrateComputeDriver) {
    let Fixture { pooled, driver, .. } = f.again().await;
    (pooled, driver)
}

#[tokio::test]
async fn a_driver_that_starts_again_withdraws_the_route_of_each_retired_launch() {
    let f = fixture();
    for id in ["s1", "s2"] {
        f.create(id).await.unwrap();
        f.stop(id).await.unwrap();
    }
    let (kept, gone) = (f.launch("s1"), f.launch("s2"));
    assert_eq!(
        (kept.state, gone.state),
        (LaunchState::Retired, LaunchState::Retired)
    );
    // The boots of s3 and s4 go on, and a stop of s4 ended with no result.
    for id in ["s3", "s4"] {
        f.create(id).await.unwrap();
    }
    let (live, stops) = (f.launch("s3"), f.launch("s4"));
    drop(f.pooled.launches.stop("s4", &stops.actor_uid));
    assert_eq!(f.launch("s4").state, LaunchState::Stopping);
    // s2 goes away with no delete through the driver.
    let request = ateapi::DeleteActorRequest {
        actor: Some(ateapi::ObjectRef {
            atespace: config().substrate.atespace,
            name: "s2".to_string(),
        }),
        options: None,
    };
    substrate::ActorWriter::delete_actor(&*f.fake, request)
        .await
        .unwrap();

    // The pool gets both withdrawals again: the one of the actor that is
    // gone before its record goes.
    let (pooled, driver) = started_again(&f).await;
    assert!(pooled.withdrawn(&kept.route) && pooled.withdrawn(&gone.route));
    // The pool keeps the instance of a boot that is not over.
    assert!(!pooled.withdrawn(&live.route) && !pooled.withdrawn(&stops.route));
    assert_eq!(driver.registry.launch("s1"), Some(kept.clone()));
    assert!(!driver.registry.holds("s2"));

    // The process after that one has no record of s2.
    let (pooled, _driver) = started_again(&f).await;
    assert_eq!(
        pooled.supervision.controller().pool_withdrawals(),
        [kept.route]
    );
}

/// The file of the sandbox `id` is the one of a driver before this one,
/// which kept the cause `text` on the launch, and no explicit stop.
fn kept_on_the_launch(f: &Fixture, id: &str, text: &str) {
    let path = f._dir.path().join(format!("sandboxes/{id}.json"));
    let file = std::fs::read(&path).unwrap();
    let mut file: serde_json::Value = serde_json::from_slice(&file).unwrap();
    file["launch"]["failure"] = text.into();
    file.as_object_mut().unwrap().remove("stop");
    std::fs::write(&path, file.to_string()).unwrap();
}

#[tokio::test]
async fn a_driver_that_starts_again_converts_the_records_of_a_driver_before_it() {
    use crate::supervision::SUPERVISOR_FAILED;
    use crate::verdict::NOT_HOSTED;

    let f = fixture();
    for id in ["s1", "s2", "s3", "s4"] {
        f.create(id).await.unwrap();
    }
    // A stop of s2 ended with no result, and s4 is stopped.
    drop(f.pooled.launches.stop("s2", &f.launch("s2").actor_uid));
    f.stop("s4").await.unwrap();
    // The sandbox, the cause that the driver before this one kept on its
    // launch, and the reason of the cause that the sandbox has after the
    // load.
    let rows = [
        (
            "s1",
            WORKSPACE_VALIDATION_FAILED_MESSAGE,
            Some(CONDITION_WORKSPACE_VALIDATION_FAILED),
        ),
        ("s2", SUPERVISOR_FAILED, Some("SupervisorFailed")),
        ("s3", "the sandbox instance ended with exit code 3", None),
        ("s4", NOT_HOSTED, Some("SupervisorFailed")),
    ];
    for (id, text, _) in rows {
        kept_on_the_launch(&f, id, text);
    }

    let again = f.again().await;
    let (pooled, driver) = (&again.pooled, &again.driver);
    for (id, text, reason) in rows {
        let (before, launch) = (f.launch(id), driver.registry.launch(id).unwrap());
        let admitted = pooled.launches.admit(&launch.route, &launch.leaf_sha256);
        let terms = pooled.launches.terms(std::slice::from_ref(&launch.route));
        let term = terms.unwrap().routes.remove(&launch.route).unwrap();
        let request = GetSandboxRequest {
            sandbox_id: id.to_string(),
            ..Default::default()
        };
        let got = driver.get_sandbox(Request::new(request)).await.unwrap();
        let conditions = got.into_inner().sandbox.unwrap().status.unwrap().conditions;
        let ready = conditions.iter().find(|c| c.r#type == "Ready").unwrap();
        let view = driver.registry.view(id).unwrap();
        let cause = view.cause(&launch.actor_uid);
        let Some(reason) = reason else {
            // An end with an exit code is no cause: the launch is as it was,
            // and its route stays.
            assert_eq!((&launch, cause), (&before, None));
            assert!(!pooled.withdrawn(&launch.route));
            assert!(matches!(term, Term::Live { .. }), "{term:?}");
            assert_ne!(admitted.err().as_deref(), Some("the launch is retired"));
            assert_eq!(ready.status, "True");
            continue;
        };
        // The boot is over, and the sandbox has the cause. The driver owes
        // no call for it.
        let retired = Launched {
            state: LaunchState::Retired,
            ..before
        };
        assert_eq!(launch, retired, "{id}");
        let cause = cause.unwrap();
        assert!(cause.activation.is_some(), "{id}");
        assert_eq!(
            (&cause.activation, cause.owes),
            (&launch.activation_uid, None),
            "{id}"
        );
        assert!(pooled.withdrawn(&launch.route), "{id}");
        assert_eq!(admitted.unwrap_err(), "the launch is retired", "{id}");
        assert_eq!(term, Term::Gone, "{id}");
        assert_eq!(
            [&ready.status, &ready.reason, &ready.message],
            ["False", reason, text],
            "{id}"
        );
        // No stop acknowledged the cause: nothing says Stopped, also for
        // the actor of s4, which is suspended.
        assert_eq!(conditions.len(), 1, "{id}");
    }

    // The gateway stops s4. The actor is suspended: no call, and the
    // sandbox is Stopped with the text of its cause.
    assert_eq!(f.state("s4"), Some(ActorState::Suspended));
    f.fake.take_calls();
    let stop = StopSandboxRequest {
        sandbox_id: "s4".to_string(),
        ..Default::default()
    };
    driver.stop_sandbox(Request::new(stop)).await.unwrap();
    assert_eq!(f.fake.take_calls(), ["GetActor s4"]);
    let get = GetSandboxRequest {
        sandbox_id: "s4".to_string(),
        ..Default::default()
    };
    let got = driver.get_sandbox(Request::new(get)).await.unwrap();
    stopped_with(&got.into_inner().sandbox.unwrap(), NOT_HOSTED);
}

#[tokio::test]
async fn reap_orphans_withdraws_each_route_before_a_record_goes_and_one_record_that_stays_loses_no_other()
 {
    // The launch of the record that stays is `launched`, then `stopping`.
    for stopping in [false, true] {
        let f = fixture();
        for id in ["s1", "s2", "s3"] {
            f.create(id).await.unwrap();
        }
        if stopping {
            drop(f.pooled.launches.stop("s1", &f.launch("s1").actor_uid));
            assert_eq!(f.launch("s1").state, LaunchState::Stopping);
        }
        let (first, second, kept) = (f.launch("s1"), f.launch("s2"), f.launch("s3"));
        // s1 and s2 go away with no delete through the driver.
        for id in ["s1", "s2"] {
            let request = ateapi::DeleteActorRequest {
                actor: Some(ateapi::ObjectRef {
                    atespace: config().substrate.atespace,
                    name: id.to_string(),
                }),
                options: None,
            };
            substrate::ActorWriter::delete_actor(&*f.fake, request)
                .await
                .unwrap();
        }
        // The registry can remove no file of s1, the first record of the
        // pass.
        let file = f._dir.path().join("sandboxes/s1.json");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();

        let err = f.driver.reap_orphans(&f.live().await).unwrap_err();
        assert_eq!(err.code(), Code::Internal, "{err}");
        assert!(err.message().starts_with("registry entry of s1: "), "{err}");
        // The pool ends the instance of each actor that is gone, also of
        // the one whose record stays.
        let withdrawn = |launch: &Launched| f.pooled.withdrawn(&launch.route);
        assert!(withdrawn(&first) && withdrawn(&second) && !withdrawn(&kept));
        // The record after the one that stays is gone.
        let holds = |id: &str| f.driver.registry.holds(id);
        assert!(holds("s1") && !holds("s2") && holds("s3"));
        // The boot of the record that stays is over in this process: the
        // front gets Gone for its route, and the entry names its actor.
        assert_eq!(f.term(&first), Term::Gone, "{stopping}");
        assert!(!f.admits(&first), "{stopping}");
        let stays = f.launch("s1");
        assert_eq!(
            (stays.state, &stays.actor_uid, &stays.route),
            (LaunchState::Retired, &first.actor_uid, &first.route)
        );

        // The pass of the next start removes the record that stayed.
        std::fs::remove_dir(&file).unwrap();
        assert_eq!(f.driver.reap_orphans(&f.live().await).unwrap(), 1);
        assert!(!holds("s1") && holds("s3"));
    }
}

#[tokio::test]
async fn a_driver_that_starts_again_ends_the_boot_of_a_gone_actor_whose_record_stays() {
    for stopping in [false, true] {
        let f = fixture();
        f.create("s1").await.unwrap();
        if stopping {
            drop(f.pooled.launches.stop("s1", &f.launch("s1").actor_uid));
        }
        let launch = f.launch("s1");
        let live = [LaunchState::Launched, LaunchState::Stopping][usize::from(stopping)];
        assert_eq!(launch.state, live);
        // s1 goes away with no delete through the driver.
        let id = "s1";
        let request = ateapi::DeleteActorRequest {
            actor: Some(ateapi::ObjectRef {
                atespace: config().substrate.atespace,
                name: id.to_string(),
            }),
            options: None,
        };
        substrate::ActorWriter::delete_actor(&*f.fake, request)
            .await
            .unwrap();
        // The next process reads the record. Then it can remove no file
        // of s1.
        let again = fixture_on(
            f._dir.clone(),
            f.fake.clone(),
            ca("agents"),
            SystemTime::now,
        );
        assert_eq!(again.launch("s1"), launch);
        let file = f._dir.path().join("sandboxes/s1.json");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        again.driver.recover(&f.live().await);

        // Before the driver serves: the front gets Gone for the route, the
        // pool has its withdrawal, and the entry names its actor still.
        assert_eq!(again.term(&launch), Term::Gone, "{stopping}");
        assert!(again.pooled.withdrawn(&launch.route), "{stopping}");
        let stays = again.launch("s1");
        assert_eq!(
            (stays.state, &stays.actor_uid),
            (LaunchState::Retired, &launch.actor_uid)
        );
    }
}

/// The process of `f` ends while the resume of the create of `s1` is under
/// way: the launch of the record is `launching`, and the actor is
/// RESUMING. That launch.
async fn cut(f: &Fixture) -> Launched {
    f.create("s1").await.unwrap();
    let launching = |launch: &Launched| {
        Some(Launched {
            state: LaunchState::Launching,
            activation_uid: None,
            ..launch.clone()
        })
    };
    let launch = f.driver.registry.change_launch("s1", launching);
    f.fake.set_actor_state("s1", ActorState::Resuming);
    f.fake.take_calls();
    launch.unwrap().unwrap()
}

/// The calls for `s1` since the last take.
fn calls(f: &Fixture) -> Vec<String> {
    let calls = f.fake.take_calls().into_iter();
    calls.filter(|call| call.ends_with(" s1")).collect()
}

/// What the file of `s1` says of its launch: the state, and `cut_resume`
/// when the file names it.
fn on_disk(f: &Fixture) -> (String, Option<bool>) {
    let file = std::fs::read(f._dir.path().join("sandboxes/s1.json")).unwrap();
    let file: serde_json::Value = serde_json::from_slice(&file).unwrap();
    let launch = &file["launch"];
    let cut = launch
        .get("cut_resume")
        .and_then(serde_json::Value::as_bool);
    (launch["state"].as_str().unwrap().to_string(), cut)
}

/// The file of a launch that the driver goes on with the resume of.
fn kept() -> (String, Option<bool>) {
    ("retired".to_string(), Some(true))
}

/// The file of a launch whose resume a read showed over: it names no
/// `cut_resume`, as the file of a driver before this one.
fn over() -> (String, Option<bool>) {
    ("retired".to_string(), None)
}

/// The tries of `Launches::end_resume` of one process: the first one comes
/// at once, and the wait after a try doubles from 1 s to 60 s.
#[derive(Default)]
struct Tries(Duration);

impl Tries {
    /// The calls for `s1` of the next try. The clock moves into the wait
    /// after that try.
    async fn next(&mut self, f: &Fixture) -> Vec<String> {
        let half = Duration::from_millis(500);
        let step = if self.0.is_zero() { half } else { self.0 };
        tokio::time::sleep(step).await;
        self.0 = (step * 2).clamp(Duration::from_secs(1), Duration::from_secs(60));
        calls(f)
    }
}

const SENT: [&str; 2] = ["GetActor s1", "ResumeActor s1"];

#[tokio::test(start_paused = true)]
async fn a_driver_that_starts_again_goes_on_with_the_resume_of_a_launch_that_got_no_answer() {
    let f = fixture();
    let launch = cut(&f).await;
    // No agent gets the manifest of that boot from the new process: the
    // probe of the resume fails, and Substrate has the actor CRASHED.
    f.fake.before("ResumeActor", |fake| {
        fake.set_actor_state("s1", ActorState::Crashed);
        let failed = Status::internal("workflow failed at step CallAteletRestore");
        fake.fail_next("ResumeActor", failed);
    });

    let again = f.again().await;
    // The start of the driver sends no call for the actor. One write ends
    // the launch and keeps what the driver does next.
    assert!(calls(&f).is_empty());
    let cut = Launched {
        state: LaunchState::Retired,
        cut_resume: true,
        ..launch.clone()
    };
    assert_eq!(again.launch("s1"), cut);
    assert_eq!(on_disk(&f), kept());
    assert!(again.pooled.withdrawn(&launch.route));
    assert_eq!(again.term(&launch), Term::Gone);

    let mut tries = Tries::default();
    assert_eq!(tries.next(&f).await, SENT);
    // The answer of the call ends nothing: the next read does.
    assert_eq!(on_disk(&f), kept());
    assert_eq!(tries.next(&f).await, ["GetActor s1"]);
    assert_eq!(on_disk(&f), over());
    let retired = Launched {
        cut_resume: false,
        ..cut
    };
    assert_eq!(again.launch("s1"), retired);
    assert_eq!(f.state("s1"), Some(ActorState::Crashed));
    // The task ended.
    tokio::time::sleep(HOUR).await;
    assert!(calls(&f).is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_call_of_a_cut_resume_names_the_uid_and_the_version_of_its_read() {
    // After the read of the task, the actor is suspended, or the name has
    // a later actor with the same version. Substrate refuses the call for
    // both, and neither gets a boot.
    for later in [false, true] {
        let f = fixture();
        cut(&f).await;
        let template = template_name();
        f.fake.before("ResumeActor", move |fake| {
            if !later {
                return fake.set_actor_state("s1", ActorState::Suspended);
            }
            let mut version = 0;
            fake.edit_actor("s1", |actor| {
                version = actor.metadata.as_ref().unwrap().version;
            });
            fake.add_actor("s1", &template, ActorState::Suspended);
            fake.edit_actor("s1", |actor| {
                actor.metadata.as_mut().unwrap().version = version;
            });
        });

        let _again = f.again().await;
        let mut tries = Tries::default();
        assert_eq!(tries.next(&f).await, SENT, "{later}");
        assert_eq!(f.state("s1"), Some(ActorState::Suspended), "{later}");
        assert_eq!(tries.next(&f).await, ["GetActor s1"], "{later}");
        assert_eq!(on_disk(&f), over(), "{later}");
        tokio::time::sleep(HOUR).await;
        assert!(calls(&f).is_empty(), "{later}");
        assert_eq!(f.state("s1"), Some(ActorState::Suspended), "{later}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_second_restart_goes_on_with_the_cut_resume_that_the_first_one_kept() {
    let f = fixture();
    let launch = cut(&f).await;
    // The process after the first restart ends in its call.
    f.fake.hang_next_resume();
    let _first = f.again().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(calls(&f), SENT);
    assert_eq!(on_disk(&f), kept());

    // The next process has no `launching` launch: it reads what the first
    // one kept.
    let second = f.again().await;
    let cut = Launched {
        state: LaunchState::Retired,
        cut_resume: true,
        ..launch.clone()
    };
    assert_eq!(second.launch("s1"), cut);
    assert!(second.pooled.withdrawn(&launch.route));
    let mut tries = Tries::default();
    assert_eq!(tries.next(&f).await, SENT);
    // The resume of the fake ends with the actor RUNNING.
    assert_eq!(tries.next(&f).await, ["GetActor s1"]);
    assert_eq!(on_disk(&f), over());
}

/// The next process on the records of `f`, and a start of `s1` in it
/// while its task waits after a try: the start gets no ticket.
async fn refused_start(f: &Fixture) -> Fixture {
    // Substrate has an operation of the actor still: the first call of
    // the task fails, and the actor stays RESUMING.
    f.fake.fail_next("ResumeActor", held());
    let again = f.again().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(calls(f), SENT);

    let err = again.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable, "{err}");
    assert_eq!(
        err.message(),
        "the driver ends a start of actor s1 that a restart of the driver cut: try again"
    );
    // The start sent its reads only, and no agent gets a launch from it.
    let reads = calls(f);
    let read = |call: &String| call.starts_with("Get");
    assert!(!reads.is_empty() && reads.iter().all(read), "{reads:?}");
    assert_eq!(generation_of(&again.tickets, "s1"), None);
    assert_eq!(on_disk(f), kept());
    assert_eq!(f.state("s1"), Some(ActorState::Resuming));
    again
}

#[tokio::test(start_paused = true)]
async fn a_start_gets_no_ticket_while_the_driver_ends_a_cut_resume_and_passes_after_it() {
    let f = fixture();
    cut(&f).await;
    let again = refused_start(&f).await;
    // The task goes on with its own call, 1 s after its first try.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(calls(&f), SENT);
    assert_eq!(on_disk(&f), kept());
    // The read of the next try shows the resume over.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(calls(&f), ["GetActor s1"]);
    assert_eq!(on_disk(&f), over());

    again.start("s1", "generation-2").await.unwrap();
    again.took_one("generation-2");
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert_eq!(again.launch("s1").state, LaunchState::Launched);
}

#[tokio::test(start_paused = true)]
async fn a_restart_after_a_start_that_got_no_ticket_goes_on_with_the_cut_resume() {
    let f = fixture();
    let launch = cut(&f).await;
    let _again = refused_start(&f).await;
    // A new process starts in the wait of that task.
    let third = f.again().await;
    let cut = Launched {
        state: LaunchState::Retired,
        cut_resume: true,
        ..launch
    };
    assert_eq!(third.launch("s1"), cut);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(calls(&f), SENT);
}

#[tokio::test(start_paused = true)]
async fn a_cut_resume_that_the_first_read_shows_over_gets_no_call() {
    // What the first read of the task shows of the actor.
    type Shows = fn(&FakeControl);
    let rows: [(&str, Shows); 5] = [
        ("suspended", |fake| {
            fake.set_actor_state("s1", ActorState::Suspended);
        }),
        ("running", |fake| {
            fake.set_actor_state("s1", ActorState::Running);
        }),
        ("crashed", |fake| {
            fake.set_actor_state("s1", ActorState::Crashed);
        }),
        // A later actor of the name, which is RESUMING too.
        ("another uid", |fake| {
            fake.add_actor("s1", &template_name(), ActorState::Resuming);
        }),
        ("gone", |fake| fake.remove_actor("s1")),
    ];
    for (row, shows) in rows {
        let f = fixture();
        let launch = cut(&f).await;
        let again = f.again().await;
        shows(&f.fake);
        let state = f.state("s1");

        let mut tries = Tries::default();
        assert_eq!(tries.next(&f).await, ["GetActor s1"], "{row}");
        assert_eq!(on_disk(&f), over(), "{row}");
        let retired = Launched {
            state: LaunchState::Retired,
            ..launch
        };
        assert_eq!(again.launch("s1"), retired, "{row}");
        // The task ended, and the actor is as it was.
        tokio::time::sleep(HOUR).await;
        assert!(calls(&f).is_empty(), "{row}");
        assert_eq!(f.state("s1"), state, "{row}");
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_launch_that_got_no_answer_gets_a_task_for_its_resume() {
    let f = fixture();
    for id in ["s1", "s2", "s3"] {
        f.create(id).await.unwrap();
    }
    // A stop of s2 ended with no result, and the boot of s3 is over.
    drop(f.pooled.launches.stop("s2", &f.launch("s2").actor_uid));
    f.pooled.launches.retire("s3", "a test");
    let before = ["s1", "s2", "s3"].map(|id| f.launch(id));
    assert_eq!(
        before.each_ref().map(|launch| launch.state),
        [
            LaunchState::Launched,
            LaunchState::Stopping,
            LaunchState::Retired
        ]
    );
    for id in ["s1", "s2", "s3"] {
        f.fake.set_actor_state(id, ActorState::Resuming);
    }
    f.fake.take_calls();

    let again = f.again().await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let calls = f.fake.take_calls();
    let list = |call: &String| call.starts_with("ListActors ");
    assert!(calls.iter().all(list), "{calls:?}");
    for (id, before) in ["s1", "s2", "s3"].into_iter().zip(before) {
        assert_eq!(again.launch(id), before, "{id}");
        assert_eq!(f.state(id), Some(ActorState::Resuming), "{id}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_cut_resume_stays_until_a_read_shows_it_over() {
    let f = fixture();
    cut(&f).await;
    // Substrate does not answer, then it has an operation of the actor
    // still.
    f.fake.fail_next("ResumeActor", no_connection());
    f.fake.fail_next("ResumeActor", held());
    let _again = f.again().await;
    let mut tries = Tries::default();
    let stays = |row: &str| {
        let now = (on_disk(&f), f.state("s1"));
        assert_eq!(now, (kept(), Some(ActorState::Resuming)), "{row}");
    };
    for answer in ["UNAVAILABLE", "ABORTED"] {
        assert_eq!(tries.next(&f).await, SENT, "{answer}");
        stays(answer);
    }

    // A read that proves nothing gets no call, and the driver goes on.
    f.fake.fail_next("GetActor", no_connection());
    assert_eq!(tries.next(&f).await, ["GetActor s1"]);
    stays("no read");
    with_uid(&f.fake, "");
    assert_eq!(tries.next(&f).await, ["GetActor s1"]);
    with_uid(&f.fake, "uid-1");
    stays("no uid");
    let mut version = 0;
    f.fake.edit_actor("s1", |actor| {
        version = actor.metadata.as_ref().unwrap().version;
    });
    no_version(&f.fake);
    assert_eq!(tries.next(&f).await, ["GetActor s1"]);
    f.fake.edit_actor("s1", |actor| {
        actor.metadata.as_mut().unwrap().version = version;
    });
    stays("no version");
    let state = |state: ActorState| {
        f.fake.edit_actor("s1", |actor| {
            actor.status.as_mut().unwrap().state = state as i32;
        });
    };
    state(ActorState::Unspecified);
    assert_eq!(tries.next(&f).await, ["GetActor s1"]);
    state(ActorState::Resuming);
    stays("no state");

    // The next read is a whole one.
    assert_eq!(tries.next(&f).await, SENT);
    assert_eq!(tries.next(&f).await, ["GetActor s1"]);
    assert_eq!(on_disk(&f), over());
}

#[tokio::test(start_paused = true)]
async fn a_cut_resume_gets_no_call_before_the_end_of_its_launch_is_on_the_disk() {
    let f = fixture();
    let launch = cut(&f).await;
    // The registry takes no write for `s1`.
    let tmp = f._dir.path().join("sandboxes/s1.json.tmp");
    std::fs::create_dir(&tmp).unwrap();

    // Two processes, one after the other, while the registry takes no
    // write.
    let mut processes = Vec::new();
    for other in ["s2", "s3"] {
        let again = f.again().await;
        // The pool stops the instance, and the front gets Gone for the
        // route, as after a write that passed.
        assert!(again.pooled.withdrawn(&launch.route), "{other}");
        assert_eq!(again.term(&launch), Term::Gone, "{other}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        // No call for the actor. The file says `launching` still: the
        // next process finds it.
        assert!(calls(&f).is_empty(), "{other}");
        assert_eq!(on_disk(&f), ("launching".to_string(), None), "{other}");
        // A start of the sandbox gets no ticket, and another sandbox
        // works.
        let err = again.start("s1", "generation-2").await.unwrap_err();
        assert_eq!(err.code(), Code::Unavailable, "{err}");
        assert_eq!(generation_of(&again.tickets, "s1"), None, "{other}");
        assert!(calls(&f).iter().all(|call| call.starts_with("Get")));
        again.create(other).await.unwrap();
        assert_eq!(f.state(other), Some(ActorState::Running), "{other}");
        processes.push(again);
    }

    // The registry takes the write: one call, with the guards of its
    // read.
    std::fs::remove_dir(&tmp).unwrap();
    tokio::time::sleep(Duration::from_secs(10)).await;
    let calls = calls(&f);
    let resumes = calls.iter().filter(|call| *call == "ResumeActor s1");
    assert_eq!(resumes.count(), 1, "{calls:?}");
    assert!(calls.iter().all(|call| SENT.contains(&call.as_str())));
    assert_eq!(on_disk(&f), over());
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test(start_paused = true)]
async fn a_cut_resume_whose_end_the_registry_did_not_take_is_read_again() {
    let f = fixture();
    cut(&f).await;
    let _again = f.again().await;
    let mut tries = Tries::default();
    assert_eq!(tries.next(&f).await, SENT);
    // The registry takes no write for `s1` at the read that shows the
    // resume over.
    let tmp = f._dir.path().join("sandboxes/s1.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    assert_eq!(tries.next(&f).await, ["GetActor s1"]);
    assert_eq!(on_disk(&f), kept());
    std::fs::remove_dir(&tmp).unwrap();
    assert_eq!(tries.next(&f).await, ["GetActor s1"]);
    assert_eq!(on_disk(&f), over());
    tokio::time::sleep(HOUR).await;
    assert!(calls(&f).is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_cut_resume_gets_no_call_after_its_record_is_gone() {
    let f = fixture();
    cut(&f).await;
    f.fake.fail_next("ResumeActor", held());
    let again = f.again().await;
    let mut tries = Tries::default();
    assert_eq!(tries.next(&f).await, SENT);
    // A delete of the sandbox, in the wait of the task.
    assert!(again.delete("s1").await.unwrap());
    assert!(!again.driver.registry.holds("s1"));
    f.fake.take_calls();
    tokio::time::sleep(HOUR).await;
    assert!(calls(&f).is_empty());
}
