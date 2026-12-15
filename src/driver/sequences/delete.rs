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
    assert_eq!(cause_text(&f).unwrap(), "no child");

    // The gateway sends the delete again, and the actor is gone.
    std::fs::remove_dir(&file).unwrap();
    assert!(!f.delete("s1").await.unwrap());
    assert!(!f.driver.registry.holds("s1"));
    assert_eq!(cause_text(&f), None);
}

#[tokio::test]
async fn a_delete_whose_record_stays_ends_the_boot_with_no_write() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    assert!(matches!(f.term(&launch), Term::Live { .. }));
    // The registry can write and remove no file of the actor.
    let file = f._dir.path().join("sandboxes/s1.json");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let err = f.delete("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Internal);
    assert_eq!(f.state("s1"), None);
    assert!(f.driver.registry.holds("s1"));
    assert_eq!(f.term(&launch), Term::Gone);
    assert!(f.pooled.withdrawn(&launch.route));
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

/// The calls of the driver since the last take, with no list of a watch.
fn calls(f: &Fixture) -> Vec<String> {
    let calls = f.fake.take_calls();
    let lists = |call: &String| call.starts_with("ListActors ");
    calls.into_iter().filter(|call| !lists(call)).collect()
}

#[tokio::test(start_paused = true)]
async fn a_delete_keeps_a_later_actor_of_the_name_and_the_watch_sends_no_deleted_event() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut events = f.watch().await;
    assert_eq!(next_sandbox(&mut events).await.id, "s1");
    // The actor of the sandbox goes away with no delete through the
    // driver, and the name gets a later actor of the same template.
    f.fake
        .add_actor("s1", &template_name(), ActorState::Suspended);
    calls(&f);
    let mut notices = f.driver.notices.subscribe();

    let err = f.delete("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted, "{err}");
    assert_eq!(err.message(), "Actor s1 does not have uid uid-1");
    assert_eq!(calls(&f), ["DeleteActor s1"]);
    // The notice went out before the delete, as for each delete.
    assert!(matches!(notices.try_recv(), Ok(Notice::Deleting(id)) if id == "s1"));
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert!(f.driver.registry.holds("s1"));
    // Each list has the later actor: no event says that the sandbox is gone.
    let wait = Duration::from_secs(30);
    while let Ok(event) = tokio::time::timeout(wait, next(&mut events)).await {
        assert!(!matches!(event, Payload::Deleted(_)), "{event:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_delete_waits_for_the_create_actor_of_a_create_that_the_gateway_dropped() {
    let f = fixture();
    let answer = f.fake.hold_next("CreateActor");
    let wait = Duration::from_secs(1);
    {
        let create = f.create("s1");
        tokio::pin!(create);
        assert!(tokio::time::timeout(wait, &mut create).await.is_err());
        // The gateway drops the create here, and CreateActor is still out.
    }
    let delete = f.delete("s1");
    tokio::pin!(delete);
    assert!(tokio::time::timeout(wait, &mut delete).await.is_err());
    assert_eq!(f.state("s1"), None);

    // Substrate makes the actor. The delete goes on after it, and names it.
    answer.send(()).unwrap();
    assert!(delete.await.unwrap());
    assert_eq!(f.state("s1"), None);
    let t = template_name();
    assert_eq!(
        f.fake.take_calls(),
        [
            format!("CreateActorTemplate {t}"),
            "CreateActor s1".to_string(),
            "DeleteActor s1".to_string(),
        ]
    );
    assert!(!f.driver.registry.holds("s1"));
}

#[tokio::test]
async fn a_delete_after_a_create_actor_with_no_answer_reads_the_actor_and_names_its_uid() {
    let f = fixture();
    f.fake
        .lose_next_create_answer(Status::deadline_exceeded("no answer"));
    let err = f.create("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::DeadlineExceeded);
    // Substrate made the actor, and the entry names none.
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(f.driver.registry.view("s1").unwrap().uid(), None);
    f.fake.take_calls();

    // The name gets a later actor between the read and the delete: the
    // delete named the actor of the read, and Substrate refuses it.
    let t = template_name();
    f.fake.before("DeleteActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Suspended);
    });
    let err = f.delete("s1").await.unwrap_err();
    assert_eq!(err.message(), "Actor s1 does not have uid uid-1");
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "DeleteActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert!(f.driver.registry.holds("s1"));

    // The gateway sends the delete again: the actor that the name has now.
    assert!(f.delete("s1").await.unwrap());
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "DeleteActor s1"]);
    assert_eq!(f.state("s1"), None);
    assert!(!f.driver.registry.holds("s1"));
}

#[tokio::test]
async fn a_delete_of_an_entry_of_no_actor_keeps_an_actor_of_another_template_and_one_of_no_uid() {
    // An actor of a template that is not of this driver is not the one of
    // the sandbox: the sandbox has no actor.
    let f = fixture();
    f.driver.registry.put("s1", "name-of-s1").unwrap();
    f.fake
        .add_actor("s1", "another-template", ActorState::Running);
    assert!(!f.delete("s1").await.unwrap());
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert!(!f.driver.registry.holds("s1"));

    // A read that names no uid: a delete with no uid checks nothing.
    let f = fixture();
    f.driver.registry.put("s1", "name-of-s1").unwrap();
    f.fake
        .add_actor("s1", &template_name(), ActorState::Suspended);
    with_uid(&f.fake, "");
    let err = f.delete("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Internal, "{err}");
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert!(f.driver.registry.holds("s1"));
}
