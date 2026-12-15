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
    // An actor of the driver mode with a supervisor in each actor.
    f.fake
        .add_actor("old", "oshl-0123456789abcdef", ActorState::Running);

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

/// The entry of `s1`, with its name only, comes or goes during each of the
/// next `times` calls of `rpc`.
fn comes_and_goes(fake: &FakeControl, registry: Arc<Registry>, rpc: &'static str, times: u32) {
    if times == 0 {
        return;
    }
    fake.before(rpc, move |fake| {
        if registry.holds("s1") {
            registry.remove("s1").unwrap();
        } else {
            registry.put("s1", "name-of-s1").unwrap();
        }
        comes_and_goes(fake, registry, rpc, times - 1);
    });
}

#[tokio::test]
async fn get_and_list_read_again_when_an_entry_comes_or_goes_during_their_read() {
    let f = fixture();
    // An actor of this driver. It has no entry in the state directory, or
    // one with its name only.
    f.fake
        .add_actor("s1", &template_name(), ActorState::Running);
    let registry = &f.driver.registry;
    let get = |id: &str| {
        f.driver.get_sandbox(Request::new(GetSandboxRequest {
            sandbox_id: id.to_string(),
            ..Default::default()
        }))
    };
    let list = || {
        f.driver
            .list_sandboxes(Request::new(ListSandboxesRequest::default()))
    };
    // The entry comes during the first read, and goes during the first
    // read of the next call. The answer is one of the second read.
    for name in ["name-of-s1", "s1"] {
        comes_and_goes(&f.fake, registry.clone(), "GetActor", 1);
        let got = get("s1").await.unwrap().into_inner().sandbox.unwrap();
        assert_eq!(got.name, name);
        assert_eq!(f.fake.take_calls(), ["GetActor s1", "GetActor s1"]);
    }
    for name in ["name-of-s1", "s1"] {
        comes_and_goes(&f.fake, registry.clone(), "ListActors", 1);
        let listed = list().await.unwrap().into_inner().sandboxes;
        assert_eq!(listed[0].name, name);
        assert_eq!(f.fake.take_calls().len(), 2);
    }

    // The records change during each read: no answer.
    let changed = "the records of the driver changed during each of 3 reads";
    comes_and_goes(&f.fake, registry.clone(), "GetActor", 3);
    let err = get("s1").await.unwrap_err();
    assert_eq!((err.code(), err.message()), (Code::Unavailable, changed));
    assert_eq!(f.fake.take_calls().len(), 3);
    comes_and_goes(&f.fake, registry.clone(), "ListActors", 3);
    let err = list().await.unwrap_err();
    assert_eq!((err.code(), err.message()), (Code::Unavailable, changed));
    assert_eq!(f.fake.take_calls().len(), 3);

    // A read that finds no actor is of one moment too. A create wrote the
    // entry of its sandbox during the read, and made the actor after it.
    let (registry, t) = (registry.clone(), template_name());
    f.fake.before("GetActor", move |fake| {
        registry.put("s2", "name-of-s2").unwrap();
        fake.before("GetActor", move |fake| {
            fake.add_actor("s2", &t, ActorState::Suspended);
        });
    });
    let got = get("s2").await.unwrap().into_inner().sandbox.unwrap();
    assert_eq!(got.name, "name-of-s2");
    assert_eq!(f.fake.take_calls(), ["GetActor s2", "GetActor s2"]);
}

#[tokio::test]
async fn get_and_list_read_again_when_the_name_of_a_sandbox_changes_during_their_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    // The gateway gives the sandbox the name `name` during the next call
    // of `rpc`.
    let renames = |rpc: &'static str, name: &'static str| {
        let registry = f.driver.registry.clone();
        f.fake
            .before(rpc, move |_| registry.put("s1", name).unwrap());
    };
    // The name and the records of an answer are of one moment: the one of
    // the second read.
    renames("GetActor", "a-second-name");
    assert_eq!(f.get("s1").await.name, "a-second-name");
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "GetActor s1"]);
    renames("ListActors", "a-third-name");
    let list = f
        .driver
        .list_sandboxes(Request::new(ListSandboxesRequest::default()));
    let listed = list.await.unwrap().into_inner().sandboxes;
    assert_eq!(listed[0].name, "a-third-name");
    assert_eq!(f.fake.take_calls().len(), 2);
}

#[tokio::test]
async fn list_reads_again_when_an_entry_of_no_listed_actor_comes_or_goes_during_the_list() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();
    // No actor has the name `s2`: its entry is the one of a create that
    // made no actor yet, or of a delete whose actor is gone.
    for comes in [true, false] {
        let registry = f.driver.registry.clone();
        f.fake.before("ListActors", move |_| {
            if comes {
                registry.put("s2", "name-of-s2").unwrap();
            } else {
                registry.remove("s2").unwrap();
            }
        });
        let list = f
            .driver
            .list_sandboxes(Request::new(ListSandboxesRequest::default()));
        let listed = list.await.unwrap().into_inner().sandboxes;
        assert_eq!(listed.len(), 1, "{comes}");
        assert_eq!(listed[0].id, "s1", "{comes}");
        assert_eq!(f.fake.take_calls().len(), 2, "{comes}");
    }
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
    f.fake
        .add_actor("old", "oshl-0123456789abcdef", ActorState::Running);
    let mut events = f.watch().await;
    // No event for an actor that is not the driver's.
    let quiet = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
    assert!(quiet.is_err(), "{quiet:?}");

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
async fn watch_reports_no_delete_from_a_poll_whose_records_changed_during_its_list() {
    let f = fixture();
    f.create("s1").await.unwrap();
    // A delete of the sandbox: its notice before the first poll, and the
    // end of the launch during the list of that poll. The list has the
    // actor still.
    let launches = f.pooled.launches.clone();
    f.fake
        .before("ListActors", move |_| launches.retire("s1", "delete"));
    let mut events = f.watch().await;
    f.driver.notices.deleting("s1");
    let quiet = tokio::time::timeout(Duration::from_secs(1), events.next()).await;
    assert!(quiet.is_err(), "{quiet:?}");
    assert_eq!(f.launch("s1").state, LaunchState::Retired);

    // Substrate ends the actor, and the watch gets no second notice. The
    // next poll has the same records before and after its list, and no
    // actor of the name: the one delete of the sandbox.
    let request = ateapi::DeleteActorRequest {
        actor: Some(ateapi::ObjectRef {
            atespace: config().substrate.atespace,
            name: "s1".to_string(),
        }),
        options: None,
    };
    substrate::ActorWriter::delete_actor(&*f.fake, request)
        .await
        .unwrap();
    assert!(matches!(
        next(&mut events).await,
        Payload::Deleted(deleted) if deleted.sandbox_id == "s1"
    ));
    let quiet = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
    assert!(quiet.is_err(), "{quiet:?}");
}

#[tokio::test(start_paused = true)]
async fn watch_reports_no_delete_for_a_notice_that_comes_during_a_list_from_before_the_actor() {
    let f = fixture();
    // A create wrote the entry of its sandbox. The list of the first poll
    // is from before the actor. During it Substrate has the actor, and a
    // delete of the sandbox begins.
    f.driver.registry.put("s1", "name-of-s1").unwrap();
    f.fake
        .set_pages(vec![ateapi::ListActorsResponse::default()]);
    let (notices, t) = (f.driver.notices.clone(), template_name());
    f.fake.before("ListActors", move |fake| {
        fake.add_actor("s1", &t, ActorState::Suspended);
        notices.deleting("s1");
    });
    let mut events = f.watch().await;
    // The notice counts for the next list, which has the actor.
    assert_eq!(next_sandbox(&mut events).await.id, "s1");
    let quiet = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
    assert!(quiet.is_err(), "{quiet:?}");
}

#[tokio::test(start_paused = true)]
async fn watch_loses_no_notice_of_a_poll_whose_list_fails() {
    let f = fixture();
    f.fake.fail_next("ListActors", no_connection());
    let mut events = f.watch().await;
    // Before the first poll: an event of a call, and the delete of a
    // sandbox that no poll saw.
    let notices = &f.driver.notices;
    notices.event("s1", "Normal", "Scheduled", "a step".to_string());
    notices.deleting("s1");
    // The event goes out before the list that fails, one time.
    let first = tokio::time::timeout(Duration::from_secs(1), next(&mut events)).await;
    assert!(matches!(
        first,
        Ok(Payload::PlatformEvent(event)) if event.sandbox_id == "s1"
    ));
    // The list of the next poll works: the delete of the sandbox.
    assert!(matches!(
        next(&mut events).await,
        Payload::Deleted(deleted) if deleted.sandbox_id == "s1"
    ));
    let quiet = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
    assert!(quiet.is_err(), "{quiet:?}");
}

#[tokio::test(start_paused = true)]
async fn watch_reports_a_sandbox_that_it_did_not_see_from_a_poll_whose_records_stay() {
    // During the list of the first poll the boot of the sandbox ends, or
    // the sandbox gets another name. The watch has nothing of the sandbox
    // from a poll before.
    for renames in [false, true] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let (launches, registry) = (f.pooled.launches.clone(), f.driver.registry.clone());
        f.fake.before("ListActors", move |_| {
            if renames {
                registry.put("s1", "another-name").unwrap();
            } else {
                launches.retire("s1", "the boot ended");
            }
        });
        let mut events = f.watch().await;
        let quiet = tokio::time::timeout(Duration::from_secs(1), events.next()).await;
        assert!(quiet.is_err(), "{renames}: {quiet:?}");
        assert_eq!(f.launch("s1").state == LaunchState::Retired, !renames);

        // The next poll has the same records before and after its list.
        let seen = next_sandbox(&mut events).await;
        assert_eq!(seen.id, "s1", "{renames}");
        assert_eq!(seen.name == "another-name", renames);
    }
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
