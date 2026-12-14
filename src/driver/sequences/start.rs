// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The sequences of a start.

use super::*;

#[tokio::test]
async fn start_plans_a_new_launch_and_resumes() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    f.take_took();
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    f.took_one("generation-2");
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test]
async fn start_refuses_an_actor_whose_policy_sends_the_token_with_no_tls() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The rule of a driver before TLS.
    let network = config().network;
    f.fake.set_policy_rules(
        "s1",
        vec![ateapi::EgressRule {
            http: Some(ateapi::HttpRule {
                hostnames: vec![network.launch_host],
                ports: Some(ateapi::Ports {
                    numbers: vec![i32::from(network.launch_port)],
                    ..Default::default()
                }),
                effects: None,
            }),
            ..Default::default()
        }],
    );
    f.fake.take_calls();
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn start_records_the_name_of_a_sandbox_that_the_registry_does_not_hold() {
    let f = fixture();
    // An actor of this driver with no entry in the state directory.
    f.fake
        .add_actor("s1", &template_name(), ActorState::Suspended);
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.driver.registry.names().get("s1").map(String::as_str),
        Some("name-of-s1")
    );
}

#[tokio::test]
async fn start_suspends_an_actor_that_runs_and_reverts_a_crashed_one_before_the_resume() {
    for (state, first) in [
        // The agents take a launch at a boot only.
        (ActorState::Running, "SuspendActor s1"),
        (ActorState::Suspending, "SuspendActor s1"),
        // A resume that the driver did not start: no agent got a launch.
        (ActorState::Crashed, "RevertActor s1"),
        (ActorState::Reverting, "RevertActor s1"),
    ] {
        let f = fixture();
        f.create("s1").await.unwrap();
        f.stop("s1").await.unwrap();
        f.fake.set_actor_state("s1", state);
        f.fake.take_calls();
        f.take_took();

        f.start("s1", "generation-2").await.unwrap();
        assert_eq!(
            f.fake.take_calls(),
            [
                "GetActor s1",
                "GetActorEgressPolicy s1",
                first,
                "ResumeActor s1"
            ]
        );
        assert_eq!(f.state("s1"), Some(ActorState::Running), "{state:?}");
        f.took_one("generation-2");
    }
}

#[tokio::test]
async fn a_start_whose_launch_the_agents_did_not_take_fails() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The actor runs when the resume of the driver comes: no boot.
    f.fake.before("ResumeActor", |fake| {
        fake.set_actor_state("s1", ActorState::Running);
    });
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        err.message(),
        "actor s1 runs, and its agents did not take the launch of this start"
    );

    f.start("s1", "generation-3").await.unwrap();
}

#[tokio::test]
async fn a_resume_goes_again_while_substrate_loses_the_claim_of_a_worker() {
    let f = fixture();
    for _ in 0..2 {
        f.fake.fail_next("ResumeActor", lost_claim());
    }
    f.create("s1").await.unwrap();
    let calls = f.fake.take_calls();
    assert_eq!(calls[calls.len() - 3..], ["ResumeActor s1"; 3], "{calls:?}");
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    f.took_one("generation-1");

    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    for _ in 0..3 {
        f.fake.fail_next("ResumeActor", lost_claim());
    }
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1"
        ]
    );
    f.took_one("generation-2");
}

#[tokio::test]
async fn a_resume_stops_at_the_fourth_lost_claim() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    for _ in 0..4 {
        f.fake.fail_next("ResumeActor", lost_claim());
    }
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(
        err.message(),
        "concurrent update conflict, please retry: persistence: version conflict; 4 resumes lost the claim of a worker"
    );
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test(start_paused = true)]
async fn a_start_waits_for_a_worker_with_room_and_a_create_does_not() {
    let f = fixture();
    let began = tokio::time::Instant::now();
    f.fake.fail_next("ResumeActor", no_room());
    let err = f.create("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(err.message(), "no worker has room for the actor");
    assert_eq!(began.elapsed(), Duration::ZERO);
    f.fake.take_calls();

    for _ in 0..3 {
        f.fake.fail_next("ResumeActor", no_room());
    }
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(began.elapsed(), Duration::from_secs(6));
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1"
        ]
    );
    f.took_one("generation-2");
}

#[tokio::test(start_paused = true)]
async fn a_start_that_finds_no_room_in_two_minutes_fails_with_substrates_text() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    for _ in 0..61 {
        f.fake.fail_next("ResumeActor", no_room());
    }
    let began = tokio::time::Instant::now();
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(began.elapsed(), Duration::from_secs(120));
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(
        err.message(),
        "no worker has room for the actor; waited 120 s in 61 resumes"
    );
    assert_eq!(f.fake.take_calls().len(), 63);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test]
async fn a_failed_start_says_what_an_agent_reported() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The agent of the sandbox container has no child, and Substrate's
    // probe then ends the resume.
    let tickets = f.tickets.clone();
    f.fake.before("ResumeActor", move |_| {
        let text = "the sandbox container: no child".to_string();
        assert_eq!(tickets.report("s1", "uid-1", None, text), Reported::First);
    });
    f.fake.fail_next(
        "ResumeActor",
        Status::deadline_exceeded("the wakeup probe got no 200"),
    );
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::DeadlineExceeded);
    assert_eq!(
        err.message(),
        "the wakeup probe got no 200; an agent reported: the sandbox container: no child"
    );
}

/// The agents take the launch of the next boot, and the child of one ends.
/// That agent lets the wakeup end when the driver has its report, `text`.
/// The generation of that boot.
fn a_child_ends_at_the_next_boot(f: &Fixture, text: &'static str) -> Arc<Mutex<Option<String>>> {
    let (tickets, ended) = (f.tickets.clone(), Arc::new(Mutex::new(None)));
    f.fake.at_wakeup({
        let ended = ended.clone();
        move |name, uid| {
            let (tickets, ended) = (tickets.clone(), ended.clone());
            async move {
                let mut ended = ended.lock().unwrap();
                if let (Some(generation), None) = (agents(&tickets, &name, &uid), &*ended) {
                    let reported = tickets.report(&name, &uid, Some(&generation), text.to_string());
                    assert_eq!(reported, Reported::First);
                    *ended = Some(generation);
                }
            }
        }
    });
    ended
}

#[tokio::test]
async fn a_start_with_a_report_fails_and_frees_the_worker() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    let text = "the supervisor container: the child ended";
    let ended = a_child_ends_at_the_next_boot(&f, text);
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.message(),
        "actor s1 had no child in a container and is stopped again; an agent reported: the supervisor container: the child ended"
    );
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "GetActor s1",
            "RevertActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));

    // A later start has other keys. An agent of the boot that ended says
    // its report again while the resume of that start runs.
    let tickets = f.tickets.clone();
    f.fake.before("ResumeActor", move |_| {
        let generation = ended.lock().unwrap().clone().unwrap();
        let reported = tickets.report("s1", "uid-1", Some(&generation), text.to_string());
        assert_eq!(reported, Reported::Known);
    });
    f.start("s1", "generation-3").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
}

#[tokio::test]
async fn a_start_with_a_report_says_so_when_the_revert_fails() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    a_child_ends_at_the_next_boot(&f, "the supervisor container: the child ended");
    f.fake
        .fail_next("RevertActor", Status::unavailable("no connection"));
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.message(),
        "actor s1 runs with no child in a container; an agent reported: the supervisor container: the child ended; RevertActor failed: no connection"
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test(start_paused = true)]
async fn a_start_that_the_gateway_cancels_ends_its_ticket() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // What an agent gets while the resume runs.
    let (tickets, got) = (f.tickets.clone(), Arc::new(Mutex::new(None)));
    f.fake.before("ResumeActor", {
        let got = got.clone();
        move |_| *got.lock().unwrap() = generation_of(&tickets, "s1")
    });
    f.fake.hang_next_resume();
    // The gateway's deadline drops the call.
    tokio::time::timeout(Duration::from_secs(5), f.start("s1", "generation-2"))
        .await
        .unwrap_err();
    assert!(got.lock().unwrap().is_some());
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test(start_paused = true)]
async fn a_second_start_of_an_actor_fails_while_the_first_is_under_way() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.hang_next_resume();
    let first = f.start("s1", "generation-2");
    tokio::pin!(first);
    // The first start waits in its resume.
    tokio::time::timeout(Duration::from_secs(5), &mut first)
        .await
        .unwrap_err();
    f.fake.take_calls();

    let err = f.start("s1", "generation-3").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted);
    assert_eq!(err.message(), "another start of actor s1 is under way");
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1"]
    );
    // The agents of the boot get the launch of the first start.
    let generation = generation_of(&f.tickets, "s1").unwrap();
    assert!(generation.starts_with("generation-2-"), "{generation}");
}

#[tokio::test]
async fn a_running_sandbox_whose_agent_reports_no_child_is_not_ready_until_its_next_start() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let generation = f.took_one("generation-1");
    let report = {
        let tickets = f.tickets.clone();
        move || {
            let text = "the supervisor container: the child ended".to_string();
            let reported = tickets.report("s1", "uid-1", Some(&generation), text);
            assert_ne!(reported, Reported::OtherActor);
        }
    };
    report();
    let get = || async {
        let request = GetSandboxRequest {
            sandbox_id: "s1".to_string(),
            ..Default::default()
        };
        let got = f.driver.get_sandbox(Request::new(request)).await.unwrap();
        got.into_inner().sandbox.unwrap()
    };
    let failed = get().await;
    assert!(has(&failed, "Ready", "False"), "{failed:?}");
    let message = &failed.status.as_ref().unwrap().conditions[0].message;
    assert!(
        message.contains("the supervisor container: the child ended"),
        "{message}"
    );

    f.stop("s1").await.unwrap();
    // The agent of the boot before the stop says it again, late.
    f.fake.before("ResumeActor", move |_| report());
    f.start("s1", "generation-2").await.unwrap();
    assert!(has(&get().await, "Ready", "True"));
}

#[tokio::test]
async fn start_without_the_sandbox_or_its_launch_authentication_calls_nothing() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    for request in [
        StartSandboxRequest {
            sandbox_id: "s1".to_string(),
            launch_authentication: launch_authentication("generation-2"),
            sandbox: None,
            ..Default::default()
        },
        StartSandboxRequest {
            sandbox_id: "s1".to_string(),
            launch_authentication: Vec::new(),
            sandbox: Some(sandbox("s1")),
            ..Default::default()
        },
    ] {
        let err = f
            .driver
            .start_sandbox(Request::new(request))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition);
    }
    assert!(f.fake.take_calls().is_empty());
}
