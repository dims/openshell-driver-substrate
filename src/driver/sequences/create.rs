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
    // The agents get the launch during the resume only.
    f.took_one("generation-1");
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
async fn create_again_updates_the_egress_policy_and_resumes_and_refuses_the_actor_of_another_template()
 {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.fake.take_calls();

    // The operator let the workloads reach one more host between the two
    // creates.
    let mut config = config();
    config.network.egress.push(config::EgressHost {
        host: "model.example".to_string(),
        port: 443,
        tls: true,
    });
    let rules = shape::egress_rules(&config, None).0;
    let driver = SubstrateComputeDriver::new(
        config,
        plan::Gateway::default(),
        shape::tests::key(),
        f.fake.clone(),
        f.tickets.clone(),
        f.driver.registry.clone(),
        Notices::default(),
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
            "CreateActor s1".to_string(),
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
        .add_actor("s2", "oshl-another", ActorState::Suspended);
    let err = f.create("s2").await.unwrap_err();
    assert_eq!(err.code(), Code::AlreadyExists);
    assert_eq!(f.fake.take_calls().last().unwrap(), "GetActor s2");
    assert_eq!(f.state("s2"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn create_gives_the_actor_the_hosts_of_its_policy_when_the_configuration_says_so() {
    let f = fixture();
    let mut config = config();
    config.network.egress_from_policy = true;
    let notices = Notices::default();
    let mut events = notices.subscribe();
    let driver = SubstrateComputeDriver::new(
        config.clone(),
        plan::Gateway::default(),
        shape::tests::key(),
        f.fake.clone(),
        f.tickets.clone(),
        f.driver.registry.clone(),
        notices,
    );
    let policy = shape::tests::policy(&[("pypi.org", 443, &[]), ("**.example.com", 443, &[])]);
    let mut sandbox = sandbox("s1");
    sandbox.spec.as_mut().unwrap().policy = Some(policy.clone());
    let request = CreateSandboxRequest {
        sandbox: Some(sandbox),
    };
    driver.create_sandbox(Request::new(request)).await.unwrap();

    let (rules, _) = shape::egress_rules(&config, Some(&policy));
    assert_eq!(rules.len(), shape::egress_rules(&config, None).0.len() + 1);
    assert_eq!(f.fake.policy_rules("s1"), Some(rules));
    let Ok(Notice::Platform(of)) = events.try_recv() else {
        panic!("a platform event");
    };
    let event = of.event.unwrap();
    assert_eq!(
        [&of.sandbox_id, &event.r#type, &event.reason],
        ["s1", "Warning", "EgressSkipped"]
    );
    assert_eq!(
        event.message,
        r#"the egress policy of the actor has no rule for: "**.example.com":443"#
    );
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
