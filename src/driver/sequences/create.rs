// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The sequences of a create.

use super::*;

#[tokio::test]
async fn create_makes_the_template_the_actor_and_the_policy_and_resumes_with_a_ticket() {
    let f = fixture();
    f.create("s1").await.unwrap();

    let t = template_name();
    assert_eq!(
        f.fake.take_calls(),
        [
            format!("CreateActorTemplate {t}"),
            "CreateActor s1".to_string(),
            "GetActor s1".to_string(),
            "CreateActorEgressPolicy s1".to_string(),
            "ResumeActor s1".to_string(),
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    // The agent gets the launch during the resume only.
    let generation = f.took_one("generation-1");
    assert_eq!(generation_of(&f.tickets, "s1"), None);
    // The actor reaches the driver and the front, whatever its sandbox
    // may reach.
    assert_eq!(
        f.fake.policy_rules("s1"),
        Some(shape::egress_rules(&config()))
    );
    // The pool has the instance of the boot, and the front admits it.
    let launch = f.launch("s1");
    assert_eq!(
        (
            launch.state,
            launch.generation.as_str(),
            launch.actor_uid.as_str()
        ),
        (LaunchState::Launched, generation.as_str(), "uid-1")
    );
    let controller = f.pooled.supervision.controller();
    let assignment = controller.assignment(&launch.route).unwrap();
    assert_eq!(assignment.sandbox_id, "s1");
    assert!(f.admits(&launch));
}

#[tokio::test]
async fn a_create_with_a_ca_that_signs_nothing_sends_no_call_and_makes_no_record() {
    let f = fixture_of_a_ca_that_ends();
    assert!(no_ca(f.create("s1").await));
    assert!(f.fake.take_calls().is_empty());
    assert_eq!(f.state("s1"), None);
    assert!(f.driver.registry.names().is_empty());
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test]
async fn create_records_the_name_before_the_actor_exists() {
    let f = fixture();
    // The create ends at CreateActor: the name is on the disk before it.
    f.fake
        .fail_next("CreateActor", Status::unavailable("no connection"));
    f.create("s1").await.unwrap_err();
    assert_eq!(
        f.driver.registry.names().get("s1").map(String::as_str),
        Some("name-of-s1")
    );
    // The create ends right after CreateActor: what a watch poll between
    // the two calls sees.
    f.fake
        .fail_next("GetActor", Status::unavailable("no connection"));
    f.create("s1").await.unwrap_err();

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
}

#[tokio::test]
async fn create_refuses_an_id_that_is_no_file_name_and_makes_no_actor() {
    let f = fixture();
    let err = f.create("a/b").await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err}");
    let calls = f.fake.take_calls();
    assert!(
        !calls.iter().any(|call| call.starts_with("CreateActor ")),
        "{calls:?}"
    );
}

#[tokio::test]
async fn create_without_its_launch_authentication_calls_nothing() {
    let f = fixture();
    let mut sandbox = sandbox("s1");
    sandbox.spec.as_mut().unwrap().launch_authentication = Vec::new();
    let request = CreateSandboxRequest {
        sandbox: Some(sandbox),
    };
    let err = f
        .driver
        .create_sandbox(Request::new(request))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(f.fake.take_calls().is_empty());
}

#[tokio::test]
async fn create_again_updates_the_egress_policy_and_resumes_and_refuses_the_actor_of_another_template()
 {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();

    // The operator moved the front between the two creates.
    let mut config = config();
    config.relay.front_port = 9443;
    let rules = shape::egress_rules(&config);
    let driver = SubstrateComputeDriver::new(
        config,
        plan::Gateway::default(),
        shape::tests::key(),
        f.fake.clone(),
        f.pooled.launches.clone(),
    );
    let request = CreateSandboxRequest {
        sandbox: Some(sandbox("s1")),
    };
    driver.create_sandbox(Request::new(request)).await.unwrap();
    let t = template_name();
    assert_eq!(
        f.fake.take_calls(),
        [
            format!("CreateActorTemplate {t}"),
            // The actor that the entry names is there: no CreateActor.
            "GetActor s1".to_string(),
            "GetActor s1".to_string(),
            "CreateActorEgressPolicy s1".to_string(),
            "GetActorEgressPolicy s1".to_string(),
            "UpdateActorEgressPolicy s1".to_string(),
            // The actor of the first create runs.
            "SuspendActor s1".to_string(),
            "ResumeActor s1".to_string(),
        ]
    );
    assert_eq!(f.fake.policy_rules("s1"), Some(rules));

    f.fake
        .add_actor("s2", "oshs-another", ActorState::Suspended);
    let err = f.create("s2").await.unwrap_err();
    assert_eq!(err.code(), Code::AlreadyExists);
    assert_eq!(f.fake.take_calls().last().unwrap(), "GetActor s2");
    assert_eq!(f.state("s2"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn create_stops_at_a_template_that_substrate_refuses() {
    let f = fixture();
    f.fake.fail_next(
        "CreateActorTemplate",
        Status::invalid_argument("the image has no digest"),
    );
    let err = f.create("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(err.message().contains("the image has no digest"), "{err}");
    assert_eq!(
        f.fake.take_calls(),
        [format!("CreateActorTemplate {}", template_name())]
    );
}

#[tokio::test]
async fn create_does_not_resume_a_later_actor_of_the_name() {
    let f = fixture();
    let t = template_name();
    f.fake.before("ResumeActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Suspended);
    });
    let err = f.create("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn create_names_the_actor_that_create_actor_made_before_its_next_call() {
    let f = fixture();
    // The create ends at its first call after CreateActor.
    f.fake.fail_next("GetActor", no_connection());
    f.create("s1").await.unwrap_err();
    assert_eq!(f.fake.policy_rules("s1"), None);
    assert_eq!(generation_of(&f.tickets, "s1"), None);
    let uid = |f: &Fixture| {
        f.driver
            .registry
            .view("s1")
            .unwrap()
            .uid()
            .map(str::to_string)
    };
    assert_eq!(uid(&f).as_deref(), Some("uid-1"));
    // The name is on the disk.
    assert_eq!(uid(&f.again().await).as_deref(), Some("uid-1"));
}

#[tokio::test]
async fn create_refuses_a_later_actor_of_the_name_than_the_one_that_it_made() {
    let f = fixture();
    let t = template_name();
    f.fake.before("GetActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Suspended);
    });
    let err = f.create("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err}");
    assert_eq!(
        err.message(),
        "the sandbox of s1 is of the actor with the uid uid-1, and the name has the actor with the uid uid-2"
    );
    // No policy and no resume for the later actor.
    assert_eq!(f.fake.take_calls().last().unwrap(), "GetActor s1");
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn create_again_refuses_an_actor_that_the_entry_does_not_name() {
    // The driver ended between CreateActor and the write of the uid, or
    // CreateActor gave no answer: the entry names no actor. Then the entry
    // names the actor of the first create, and the name has a later actor.
    for names_an_actor in [false, true] {
        let f = fixture();
        if names_an_actor {
            f.create("s1").await.unwrap();
        } else {
            f.driver.registry.put("s1", "name-of-s1").unwrap();
        }
        f.fake
            .add_actor("s1", &template_name(), ActorState::Suspended);
        let before = f.driver.registry.view("s1");
        f.fake.take_calls();

        let err = f.create("s1").await.unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition, "{err}");
        let text = if names_an_actor {
            "the sandbox of s1 is of the actor with the uid uid-1, and the name has the actor with the uid uid-3"
        } else {
            "the actor s1 exists, and no create of the sandbox got it from Substrate: delete the sandbox and create it again"
        };
        assert_eq!(err.message(), text);
        // No policy and no resume for that actor, and the entry names what
        // it named. An entry that names an actor gets no CreateActor: its
        // first read ends the create.
        let calls: &[&str] = if names_an_actor {
            &["GetActor s1"]
        } else {
            &["CreateActor s1", "GetActor s1"]
        };
        assert_eq!(calls_of_s1(&f), calls);
        assert_eq!(f.state("s1"), Some(ActorState::Suspended));
        let uid = |view: Option<View>| view.and_then(|view| view.uid().map(str::to_string));
        assert_eq!(uid(f.driver.registry.view("s1")), uid(before));
    }
}

/// The calls since the last take that name `s1`.
fn calls_of_s1(f: &Fixture) -> Vec<String> {
    let calls = f.fake.take_calls().into_iter();
    calls.filter(|call| call.ends_with(" s1")).collect()
}

/// The sandbox `s1` keeps a stopped actor. Substrate deletes that actor,
/// and the answer of the delete does not come: the entry names it still.
async fn kept_after_a_delete_with_no_answer(f: &Fixture) {
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.lose_next_delete_answer(no_connection());
    let status = f.delete("s1").await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    assert_eq!(f.state("s1"), None);
    assert_eq!(f.driver.registry.view("s1").unwrap().uid(), Some("uid-1"));
    f.fake.take_calls();
}

#[tokio::test]
async fn a_delete_names_the_actor_of_a_create_that_came_after_a_delete_with_no_answer() {
    let f = fixture();
    kept_after_a_delete_with_no_answer(&f).await;
    // The gateway starts the sandbox, gets NotFound, and creates it again
    // with the same id. That create ends at the policy call.
    let status = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    assert_eq!(calls_of_s1(&f), ["GetActor s1"]);
    f.fake.fail_next("CreateActorEgressPolicy", no_connection());
    let status = f.create("s1").await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    assert_eq!(
        calls_of_s1(&f),
        [
            "GetActor s1",
            "CreateActor s1",
            "GetActor s1",
            "CreateActorEgressPolicy s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));

    // A driver that starts again has the new actor, and deletes it.
    let again = f.again().await;
    assert_eq!(
        again.driver.registry.view("s1").unwrap().uid(),
        Some("uid-3")
    );
    f.fake.take_calls();
    assert!(again.delete("s1").await.unwrap());
    assert_eq!(calls_of_s1(&f), ["DeleteActor s1"]);
    assert_eq!(f.state("s1"), None);
    assert!(!again.driver.registry.holds("s1"));
}

#[tokio::test]
async fn a_create_that_cannot_record_its_new_actor_deletes_that_actor() {
    for stays in [false, true] {
        let f = fixture();
        kept_after_a_delete_with_no_answer(&f).await;
        // The file of the entry takes no write from CreateActor on.
        let file = f._dir.path().join("sandboxes/s1.json");
        f.fake.before("CreateActor", move |_| {
            std::fs::remove_file(&file).unwrap();
            std::fs::create_dir(&file).unwrap();
        });
        if stays {
            f.fake.fail_next("DeleteActor", no_connection());
        }
        let status = f.create("s1").await.unwrap_err();
        assert_eq!(status.code(), Code::Internal, "{stays}");
        let text = status.message();
        assert!(text.starts_with("registry entry of s1: "), "{text}");
        let says = text.ends_with(", and the actor that the create made stays: no connection");
        assert_eq!(says, stays, "{text}");
        assert_eq!(
            calls_of_s1(&f),
            ["GetActor s1", "CreateActor s1", "DeleteActor s1"]
        );
        // The new actor is gone, but for a delete that failed.
        let left = if stays {
            Some(ActorState::Suspended)
        } else {
            None
        };
        assert_eq!(f.state("s1"), left, "{stays}");
        // The entry is of no actor: a delete finds an actor that stays.
        assert_eq!(f.driver.registry.view("s1").unwrap().uid(), None);
    }
}

/// The sandbox `s1` keeps an actor that runs. Substrate deletes that actor,
/// and the answer of the delete does not come: the entry names it still,
/// with the launch of its boot, which this returns.
async fn live_after_a_delete_with_no_answer(f: &Fixture) -> Launched {
    f.create("s1").await.unwrap();
    let before = f.launch("s1");
    f.fake.lose_next_delete_answer(no_connection());
    let status = f.delete("s1").await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    assert_eq!(f.state("s1"), None);
    assert!(matches!(f.term(&before), Term::Live { .. }));
    f.fake.take_calls();
    before
}

/// The registry takes no write for `s1` from now on.
fn no_write_for_s1(f: &Fixture) {
    std::fs::create_dir(f._dir.path().join("sandboxes/s1.json.tmp")).unwrap();
}

#[tokio::test]
async fn a_start_that_finds_a_later_actor_ends_the_boot_of_the_actor_before_with_no_write() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let before = f.launch("s1");
    assert!(matches!(f.term(&before), Term::Live { .. }));
    // The name has a later actor, and the registry takes no write.
    f.fake
        .add_actor("s1", &template_name(), ActorState::Suspended);
    no_write_for_s1(&f);
    let status = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert_eq!(f.term(&before), Term::Gone);
    assert!(f.pooled.withdrawn(&before.route));
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

const NO_CREATE_GOT_IT: &str = "the actor s1 exists, and no create of the sandbox got it from Substrate: delete the sandbox and create it again";

#[tokio::test]
async fn a_delete_finds_the_actor_of_a_create_with_no_answer_that_came_after_a_gone_actor() {
    // The actor before ran or was stopped, and the driver goes on or
    // starts again after the create.
    for (live, again) in [(false, false), (false, true), (true, false), (true, true)] {
        let f = fixture();
        let before = if live {
            live_after_a_delete_with_no_answer(&f).await
        } else {
            kept_after_a_delete_with_no_answer(&f).await;
            f.launch("s1")
        };
        // The gateway starts the sandbox, gets NotFound, and creates it
        // again with the same id. The answer of CreateActor does not come.
        let status = f.start("s1", "generation-2").await.unwrap_err();
        assert_eq!(status.code(), Code::NotFound, "{live} {again}");
        f.fake.lose_next_create_answer(no_connection());
        let status = f.create("s1").await.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable, "{live} {again}");
        assert_eq!(
            calls_of_s1(&f),
            ["GetActor s1", "GetActor s1", "CreateActor s1"]
        );
        // The entry is of no actor, and the boot of the actor before is
        // over.
        let of_none = View {
            name: "name-of-s1".to_string(),
            ..View::default()
        };
        assert_eq!(f.driver.registry.view("s1"), Some(of_none), "{live}");
        assert_eq!(f.term(&before), Term::Gone, "{live} {again}");
        assert!(f.pooled.withdrawn(&before.route), "{live} {again}");

        // The next create names the way out, and the delete takes it.
        let f = if again { f.again().await } else { f };
        let status = f.create("s1").await.unwrap_err();
        assert_eq!(
            (status.code(), status.message()),
            (Code::FailedPrecondition, NO_CREATE_GOT_IT),
            "{live} {again}"
        );
        assert_eq!(f.state("s1"), Some(ActorState::Suspended));
        assert!(f.delete("s1").await.unwrap(), "{live} {again}");
        assert_eq!(f.state("s1"), None, "{live} {again}");
        assert!(!f.driver.registry.holds("s1"), "{live} {again}");
    }
}

#[tokio::test]
async fn a_create_that_cannot_unbind_a_gone_actor_sends_no_create_and_ends_its_boot() {
    let f = fixture();
    let before = live_after_a_delete_with_no_answer(&f).await;
    no_write_for_s1(&f);
    let status = f.create("s1").await.unwrap_err();
    assert_eq!(status.code(), Code::Internal);
    let text = status.message();
    assert!(text.starts_with("registry entry of s1: "), "{text}");
    assert_eq!(calls_of_s1(&f), ["GetActor s1"]);
    assert_eq!(f.state("s1"), None);
    assert_eq!(f.driver.registry.view("s1").unwrap().uid(), Some("uid-1"));
    // The boot of the gone actor is over all the same.
    assert_eq!(f.term(&before), Term::Gone);
    assert!(f.pooled.withdrawn(&before.route));
}

#[tokio::test]
async fn a_create_sends_no_create_when_the_read_of_the_actor_of_its_entry_fails() {
    // A read that proves nothing: the first read fails, the second read
    // fails, a read names no uid, the actor of the entry has another
    // template. The boot of the entry goes on.
    for case in 0..4 {
        let f = fixture();
        f.create("s1").await.unwrap();
        let (before, launch) = (f.driver.registry.view("s1"), f.launch("s1"));
        f.fake.take_calls();
        match case {
            0 => f.fake.fail_next("GetActor", no_connection()),
            1 => f.fake.before("GetActor", |fake| {
                fake.before("GetActor", |fake| {
                    fake.fail_next("GetActor", no_connection());
                });
            }),
            2 => f.fake.edit_actor("s1", |actor| {
                actor.metadata.as_mut().unwrap().uid.clear();
            }),
            _ => f.fake.edit_actor("s1", |actor| {
                actor.actor_template.as_mut().unwrap().name = "oshs-another".to_string();
            }),
        }
        let status = f.create("s1").await.unwrap_err();
        let code = if case == 3 {
            Code::AlreadyExists
        } else {
            Code::Unavailable
        };
        assert_eq!(status.code(), code, "{case}");
        let calls: &[&str] = if case == 1 {
            &["GetActor s1", "GetActor s1"]
        } else {
            &["GetActor s1"]
        };
        assert_eq!(calls_of_s1(&f), calls, "{case}");
        assert_eq!(f.driver.registry.view("s1"), before, "{case}");
        assert!(matches!(f.term(&launch), Term::Live { .. }), "{case}");
        assert!(!f.pooled.withdrawn(&launch.route), "{case}");
    }
}

#[tokio::test]
async fn a_create_ends_the_boot_of_the_entry_for_a_later_actor_of_the_name() {
    // The later actor is there at the first read of the create or at the
    // second one, and has the template of the sandbox or another one. The
    // registry takes no write.
    for (second, ours) in [(false, true), (false, false), (true, true), (true, false)] {
        let f = fixture();
        f.create("s1").await.unwrap();
        let launch = f.launch("s1");
        f.fake.take_calls();
        let template = if ours {
            template_name()
        } else {
            "oshs-another".to_string()
        };
        let later = {
            let template = template.clone();
            move |fake: &FakeControl| fake.add_actor("s1", &template, ActorState::Suspended)
        };
        if second {
            f.fake
                .before("GetActor", |fake| fake.before("GetActor", later));
        } else {
            later(&f.fake);
        }
        no_write_for_s1(&f);

        let err = f.create("s1").await.unwrap_err();
        let refusal = if ours {
            "the sandbox of s1 is of the actor with the uid uid-1, and the name has the actor with the uid uid-3".to_string()
        } else {
            format!(
                "actor s1 exists with template {template}, not {}",
                template_name()
            )
        };
        let code = if ours {
            Code::FailedPrecondition
        } else {
            Code::AlreadyExists
        };
        assert_eq!((err.code(), err.message()), (code, refusal.as_str()));
        let calls: &[&str] = if second {
            &["GetActor s1", "GetActor s1"]
        } else {
            &["GetActor s1"]
        };
        assert_eq!(calls_of_s1(&f), calls, "{second} {ours}");
        // The boot of the actor of the entry is over before the create
        // returns, and the entry names that actor still.
        assert_eq!(f.term(&launch), Term::Gone, "{second} {ours}");
        assert!(f.pooled.withdrawn(&launch.route), "{second} {ours}");
        assert_eq!(f.driver.registry.view("s1").unwrap().uid(), Some("uid-1"));
        assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    }
}

#[tokio::test]
async fn a_create_forgets_the_report_of_a_gone_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // A start fails with a report of the agent.
    let launches = f.pooled.launches.clone();
    let text = "the sandbox container: no child";
    f.fake.before("ResumeActor", move |_| {
        assert_eq!(reported(&launches, None, text), Reported::First);
    });
    f.fake.fail_next("ResumeActor", no_connection());
    f.start("s1", "generation-2").await.unwrap_err();
    // A delete that failed keeps the report for its retry.
    f.fake.lose_next_delete_answer(no_connection());
    f.delete("s1").await.unwrap_err();
    assert_eq!(f.tickets.failed("s1", "uid-1").as_deref(), Some(text));
    // The create ends before the ticket of a new actor.
    f.fake.lose_next_create_answer(no_connection());
    f.create("s1").await.unwrap_err();
    assert_eq!(f.tickets.failed("s1", "uid-1"), None);
}

#[tokio::test]
async fn a_create_sends_no_create_actor_for_an_entry_whose_actor_goes_after_its_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();
    // The actor of the entry is there at the first read of the create,
    // and Substrate ends a delete of it before the next one.
    f.fake.before("GetActor", |fake| {
        fake.before("GetActor", |fake| fake.remove_actor("s1"));
    });
    let status = f.create("s1").await.unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    assert_eq!(calls_of_s1(&f), ["GetActor s1", "GetActor s1"]);
    // The actor is gone: its boot is over before the create returns, and
    // the entry names it still.
    assert_eq!(f.term(&launch), Term::Gone);
    assert!(f.pooled.withdrawn(&launch.route));
    assert_eq!(f.driver.registry.view("s1").unwrap().uid(), Some("uid-1"));

    // The next create finds no actor: the entry is of no actor before
    // its CreateActor, and then of the actor that the call made.
    f.create("s1").await.unwrap();
    assert_eq!(
        calls_of_s1(&f),
        [
            "GetActor s1",
            "CreateActor s1",
            "GetActor s1",
            "CreateActorEgressPolicy s1",
            "ResumeActor s1"
        ]
    );
    assert_eq!(f.driver.registry.view("s1").unwrap().uid(), Some("uid-3"));
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_create_writes_an_entry_of_no_actor_again_before_its_create_actor() {
    // The file takes the write, or it takes no write.
    for blocked in [false, true] {
        let f = fixture();
        // The write of a uid ended after its rename: the file names an
        // actor, which is gone, and the map names none.
        f.driver.registry.put("s1", "name-of-s1").unwrap();
        let file = f._dir.path().join("sandboxes/s1.json");
        let mut on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        on_disk["actor_uid"] = "uid-gone".into();
        std::fs::write(&file, serde_json::to_vec(&on_disk).unwrap()).unwrap();
        let reopened = Registry::open(f._dir.path().join("sandboxes")).unwrap();
        assert_eq!(reopened.view("s1").unwrap().uid(), Some("uid-gone"));
        if blocked {
            no_write_for_s1(&f);
        }
        f.fake.lose_next_create_answer(no_connection());
        let status = f.create("s1").await.unwrap_err();
        if blocked {
            assert_eq!(status.code(), Code::Internal);
            assert!(calls_of_s1(&f).is_empty());
            assert_eq!(f.state("s1"), None);
            continue;
        }
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(calls_of_s1(&f), ["CreateActor s1"]);
        // A driver that starts again has an entry of no actor, and its
        // delete finds the actor that the create made.
        let again = f.again().await;
        assert_eq!(again.driver.registry.view("s1").unwrap().uid(), None);
        assert!(again.delete("s1").await.unwrap());
        assert_eq!(f.state("s1"), None);
        assert!(!again.driver.registry.holds("s1"));
    }
}
