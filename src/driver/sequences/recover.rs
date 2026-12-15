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
