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

    f.fake
        .fail_next("ListActors", Status::unavailable("no connection"));
    f.driver.reap_orphans().await.unwrap_err();
    assert!(f.driver.registry.holds("s2"), "a failed list drops nothing");

    assert_eq!(f.driver.reap_orphans().await.unwrap(), 1);
    let names = f.driver.registry.names();
    assert_eq!(names.keys().collect::<Vec<_>>(), ["s1"]);
    // The pool ends the instance of the actor that is gone.
    assert!(f.pooled.withdrawn(&gone.route) && !f.pooled.withdrawn(&kept.route));
}

/// The driver of a new process on the state directory of `f`, after what a
/// driver does when it starts, and its pool, which knows no withdrawal of
/// the process before it.
async fn started_again(f: &Fixture) -> (Pooled, SubstrateComputeDriver) {
    let registry = Arc::new(Registry::open(f._dir.path().join("sandboxes")).unwrap());
    let pooled = pooled_with(registry, Arc::default(), Notices::default());
    let driver = SubstrateComputeDriver::new(
        config(),
        plan::Gateway::default(),
        shape::tests::key(),
        f.fake.clone(),
        pooled.launches.clone(),
    );
    driver.recover().await;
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
