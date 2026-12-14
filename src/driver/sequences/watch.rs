// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver reports: list, get and watch. And `ensure_workspace`.

use super::*;

#[tokio::test]
async fn list_and_get_report_the_drivers_actors_under_the_gateways_names() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake
        .add_actor("foreign", "another-template", ActorState::Running);

    let listed = f
        .driver
        .list_sandboxes(Request::new(ListSandboxesRequest::default()))
        .await
        .unwrap()
        .into_inner()
        .sandboxes;
    let ids: Vec<(&str, &str)> = listed
        .iter()
        .map(|s| (s.id.as_str(), s.name.as_str()))
        .collect();
    assert_eq!(ids, [("s1", "name-of-s1")]);
    assert!(has(&listed[0], "Ready", "True"));

    let get = |id: &str| {
        f.driver.get_sandbox(Request::new(GetSandboxRequest {
            sandbox_id: id.to_string(),
            ..Default::default()
        }))
    };
    let got = get("s1").await.unwrap().into_inner().sandbox.unwrap();
    assert_eq!(got, listed[0]);
    let err = get("missing").await.unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert_eq!(err.message(), "sandbox missing not found");
}

#[tokio::test]
async fn a_crashed_actor_reports_substrates_reason() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.set_actor_state("s1", ActorState::Crashed);
    let request = GetSandboxRequest {
        sandbox_id: "s1".to_string(),
        ..Default::default()
    };
    let got = f.driver.get_sandbox(Request::new(request)).await.unwrap();
    let conditions = got.into_inner().sandbox.unwrap().status.unwrap().conditions;
    let [ready] = conditions.as_slice() else {
        panic!("{conditions:?}");
    };
    assert_eq!(
        (ready.r#type.as_str(), ready.status.as_str()),
        ("Ready", "False")
    );
    assert!(ready.message.contains(CRASH_MESSAGE), "{}", ready.message);
}

#[tokio::test]
async fn list_walks_every_page_and_scopes_the_atespace() {
    let actor = |name: &str| ateapi::Actor {
        metadata: Some(ateapi::ResourceMetadata {
            name: name.to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let page = |actors: Vec<ateapi::Actor>, next: &str| ateapi::ListActorsResponse {
        actors,
        next_page_token: next.to_string(),
    };
    let fake = FakeControl::default();
    // An empty page with a continuation token is legal.
    fake.set_pages(vec![
        page(vec![actor("a")], "p2"),
        page(vec![], "p3"),
        page(vec![actor("b")], ""),
    ]);

    let actors = substrate::list_atespace_actors(&fake, "ws").await.unwrap();
    let names: Vec<&str> = actors
        .iter()
        .map(|a| a.metadata.as_ref().unwrap().name.as_str())
        .collect();
    assert_eq!(names, ["a", "b"]);
    assert_eq!(
        fake.take_calls(),
        [
            "ListActors ws 1000 \"\"",
            "ListActors ws 1000 \"p2\"",
            "ListActors ws 1000 \"p3\"",
        ]
    );
}

#[tokio::test]
async fn ensure_workspace_creates_the_atespace_only_when_it_is_missing() {
    let f = fixture();
    let ensure = || {
        f.driver
            .ensure_workspace(Request::new(EnsureWorkspaceRequest::default()))
    };
    let atespace = config().substrate.atespace;
    ensure().await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        [
            format!("GetAtespace {atespace}"),
            format!("CreateAtespace {atespace}")
        ]
    );
    ensure().await.unwrap();
    assert_eq!(f.fake.take_calls(), [format!("GetAtespace {atespace}")]);
}

#[tokio::test(start_paused = true)]
async fn watch_reports_a_new_a_changed_and_a_deleted_sandbox_of_the_driver() {
    let f = fixture();
    f.fake
        .add_actor("foreign", "another-template", ActorState::Running);
    let mut events = f.watch().await;

    f.create("s1").await.unwrap();
    let created = next_sandbox(&mut events).await;
    assert_eq!(
        (created.id.as_str(), created.name.as_str()),
        ("s1", "name-of-s1")
    );
    assert!(has(&created, "Ready", "True"));
    // No event while the actor does not change.
    let quiet = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
    assert!(quiet.is_err(), "{quiet:?}");

    f.stop("s1").await.unwrap();
    let stopped = next_sandbox(&mut events).await;
    assert!(has(&stopped, "Suspended", "True") && !has(&stopped, "Ready", "True"));

    f.delete("s1").await.unwrap();
    assert!(matches!(
        next(&mut events).await,
        Payload::Deleted(deleted) if deleted.sandbox_id == "s1"
    ));
}

#[tokio::test(start_paused = true)]
async fn watch_reports_a_start_that_waits_for_room_and_a_lost_claim() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    let mut events = f.watch().await;
    f.fake.fail_next("ResumeActor", no_room());
    f.fake.fail_next("ResumeActor", lost_claim());
    f.start("s1", "generation-2").await.unwrap();

    let mut platform = Vec::new();
    while platform.len() < 2 {
        if let Payload::PlatformEvent(of) = next(&mut events).await {
            let event = of.event.unwrap();
            assert!(event.event_time.is_some());
            assert_eq!(
                (of.sandbox_id.as_str(), event.source.as_str()),
                ("s1", "substrate")
            );
            platform.push((event.reason, event.message));
        }
    }
    assert_eq!(
        platform,
        [
            (
                "WaitingForRoom".to_string(),
                "no worker has room for the actor; the start waits up to 120 s".to_string()
            ),
            (
                "ClaimLost".to_string(),
                "concurrent update conflict, please retry: persistence: version conflict"
                    .to_string()
            ),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn watch_reports_a_sandbox_that_started_and_stopped_between_two_polls() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    let mut events = f.watch().await;
    let stopped = next_sandbox(&mut events).await;
    assert!(has(&stopped, "Suspended", "True"));

    // Both between two polls. After a suspend from the Substrate side the
    // gateway, which saw the supervisor come and go, shows Provisioning
    // until the driver says what the sandbox is.
    f.start("s1", "generation-2").await.unwrap();
    f.stop("s1").await.unwrap();
    assert_eq!(next_sandbox(&mut events).await, stopped);
}

#[tokio::test(start_paused = true)]
async fn watch_reports_the_delete_of_a_sandbox_that_no_poll_saw() {
    let f = fixture();
    let mut events = f.watch().await;
    f.create("s1").await.unwrap();
    assert_eq!(next_sandbox(&mut events).await.id, "s1");

    // Both between two polls.
    f.create("s2").await.unwrap();
    f.delete("s2").await.unwrap();
    assert!(matches!(
        next(&mut events).await,
        Payload::Deleted(deleted) if deleted.sandbox_id == "s2"
    ));
}

#[tokio::test(start_paused = true)]
async fn watch_reports_a_delete_that_ends_before_its_first_poll() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut events = f.watch().await;
    f.delete("s1").await.unwrap();
    assert!(matches!(
        next(&mut events).await,
        Payload::Deleted(deleted) if deleted.sandbox_id == "s1"
    ));
}

#[tokio::test(start_paused = true)]
async fn close_watches_ends_the_open_watch_and_a_later_one() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut events = f.watch().await;
    next_sandbox(&mut events).await;

    f.driver.close_watches();

    for mut events in [events, f.watch().await] {
        let ended = async { while events.next().await.is_some() {} };
        tokio::time::timeout(Duration::from_secs(60), ended)
            .await
            .expect("the watch did not end");
    }
}

#[tokio::test(start_paused = true)]
async fn watch_reports_what_substrate_does_with_an_actor_and_sends_no_call() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let mut events = f.watch().await;
    assert!(has(&next_sandbox(&mut events).await, "Ready", "True"));

    // An operator's suspend is a stop.
    let request = ateapi::SuspendActorRequest {
        actor: Some(ateapi::ObjectRef {
            atespace: config().substrate.atespace,
            name: "s1".to_string(),
        }),
        options: None,
    };
    substrate::ActorWriter::suspend_actor(&*f.fake, request)
        .await
        .unwrap();
    f.fake.take_calls();
    let launch = f.launch("s1");
    assert_eq!(launch.state, LaunchState::Launched);
    let stopped = next_sandbox(&mut events).await;
    assert!(has(&stopped, "Suspended", "True") && !has(&stopped, "Ready", "True"));
    // The poll that saw it ended the instance of the boot.
    assert_eq!(f.launch("s1").state, LaunchState::Retired);
    assert!(f.pooled.withdrawn(&launch.route));

    // An operator's resume: no agent gets a launch, and Substrate's probe
    // ends the resume.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    let resuming = next_sandbox(&mut events).await;
    assert!(!has(&resuming, "Suspended", "True") && !has(&resuming, "Ready", "True"));
    f.fake.set_actor_state("s1", ActorState::Crashed);
    let crashed = next_sandbox(&mut events).await;
    let message = &crashed.status.as_ref().unwrap().conditions[0].message;
    assert!(message.contains(CRASH_MESSAGE), "{message}");

    let calls = f.fake.take_calls();
    assert!(
        calls.iter().all(|call| call.starts_with("ListActors ")),
        "{calls:?}"
    );
}
