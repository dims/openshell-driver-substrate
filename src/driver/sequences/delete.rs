// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The sequences of a delete.

use super::*;

#[tokio::test]
async fn delete_removes_the_actor_and_the_report() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let generation = f.took_one("generation-1");
    let reported = reported(&f.pooled.launches, Some(&generation), "no child");
    assert_eq!(reported, Reported::First);
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    let mut notices = f.driver.notices.subscribe();

    assert!(f.delete("s1").await.unwrap());
    assert_eq!(f.fake.take_calls(), ["DeleteActor s1"]);
    assert!(matches!(notices.try_recv(), Ok(Notice::Deleting(id)) if id == "s1"));
    assert_eq!(f.state("s1"), None);
    assert_eq!(f.tickets.failed("s1", "uid-1"), None);
    assert!(!f.driver.registry.holds("s1"));

    assert!(!f.delete("s1").await.unwrap(), "the actor is gone");
}

#[tokio::test]
async fn a_delete_that_does_not_remove_the_registry_entry_keeps_the_report() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let generation = f.took_one("generation-1");
    let reported = reported(&f.pooled.launches, Some(&generation), "no child");
    assert_eq!(reported, Reported::First);
    // The registry can write and remove no file of the actor.
    let file = f._dir.path().join("sandboxes/s1.json");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    f.fake.take_calls();

    let err = f.delete("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Internal);
    assert_eq!(f.fake.take_calls(), ["DeleteActor s1"]);
    assert!(f.driver.registry.holds("s1"));
    assert_eq!(f.tickets.failed("s1", "uid-1").unwrap(), "no child");

    // The gateway sends the delete again, and the actor is gone.
    std::fs::remove_dir(&file).unwrap();
    assert!(!f.delete("s1").await.unwrap());
    assert!(!f.driver.registry.holds("s1"));
    assert_eq!(f.tickets.failed("s1", "uid-1"), None);
}

#[tokio::test]
async fn delete_ends_the_instance_of_a_sandbox_that_runs_and_of_an_actor_that_is_gone() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.create("s2").await.unwrap();
    let (first, second) = (f.launch("s1"), f.launch("s2"));
    let withdrawn = |launch: &Launched| f.pooled.withdrawn(&launch.route);
    assert!(!withdrawn(&first) && !withdrawn(&second));

    // No start is under way, and the instance has its record only.
    assert!(f.delete("s1").await.unwrap());
    assert!(withdrawn(&first) && !withdrawn(&second));
    assert!(!f.admits(&first));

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
    assert!(!f.delete("s2").await.unwrap());
    assert!(withdrawn(&second));
    assert!(!f.driver.registry.holds("s2"));
}

#[tokio::test]
async fn a_failed_delete_names_the_sandbox_to_the_watch_loops_and_keeps_its_entry() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut notices = f.driver.notices.subscribe();
    f.fake
        .fail_next("DeleteActor", Status::unavailable("no connection"));
    let err = f.delete("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert!(matches!(notices.try_recv(), Ok(Notice::Deleting(id)) if id == "s1"));
    assert!(f.driver.registry.holds("s1"));
    // The sandbox runs as before the delete.
    let launch = f.launch("s1");
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
}
