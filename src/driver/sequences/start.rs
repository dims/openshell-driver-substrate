// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The sequences of a start.

use super::*;
use crate::endpoint::tests::log_from;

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
    for (state, stop) in [
        (ActorState::Suspended, None),
        // The start takes the actor of its read, and ends its boot.
        (ActorState::Running, Some("SuspendActor s1")),
    ] {
        let f = fixture();
        // An actor of this driver with no entry in the state directory.
        f.fake.add_actor("s1", &template_name(), state);
        f.start("s1", "generation-2").await.unwrap();
        assert_eq!(
            f.driver.registry.names().get("s1").map(String::as_str),
            Some("name-of-s1"),
            "{state:?}"
        );
        let calls = ["GetActor s1", "GetActorEgressPolicy s1"].into_iter();
        let calls = calls.chain(stop).chain(["ResumeActor s1"]);
        assert_eq!(f.fake.take_calls(), calls.collect::<Vec<_>>(), "{state:?}");
    }
}

#[tokio::test]
async fn start_suspends_an_actor_that_runs_and_reverts_a_crashed_one_before_the_resume() {
    for (state, first) in [
        // The agent takes a launch at a boot only.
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
async fn a_start_of_an_actor_that_runs_ends_the_instance_of_the_boot_before_it() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    f.fake.take_calls();

    // What the driver has at each call of the start.
    let at = Arc::new(Mutex::new(Vec::new()));
    for rpc in ["SuspendActor", "ResumeActor"] {
        f.fake.before(rpc, {
            let (seen, at) = (seen_at(&f, &first.route), at.clone());
            move |_| at.lock().unwrap().push(seen())
        });
    }
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        *at.lock().unwrap(),
        [(LaunchState::Stopping, false), (LaunchState::Retired, true)]
    );
    // The boot of the start has its own route.
    let second = f.launch("s1");
    assert_eq!(second.state, LaunchState::Launched);
    assert_ne!(second.route, first.route);
    assert!(f.admits(&second) && !f.admits(&first));
    assert!(!f.pooled.withdrawn(&second.route));

    // A suspend that fails: the sandbox runs on, with its instance.
    let no_connection = || Status::unavailable("no connection");
    f.fake.fail_next("SuspendActor", no_connection());
    f.start("s1", "generation-3").await.unwrap_err();
    assert_eq!(f.launch("s1"), second);
    assert!(f.admits(&second) && !f.pooled.withdrawn(&second.route));

    // A suspend whose answer is lost: the actor is suspended, and its boot
    // is over.
    f.fake.before("SuspendActor", |fake| {
        fake.set_actor_state("s1", ActorState::Suspended);
    });
    f.fake.fail_next("SuspendActor", no_connection());
    f.start("s1", "generation-3").await.unwrap_err();
    assert_eq!(f.launch("s1").state, LaunchState::Retired);
    assert!(f.pooled.withdrawn(&second.route));
}

/// `s1` runs the boot of a start of `generation-2`. The launch of that
/// boot.
async fn boot_of_a_start(f: &Fixture) -> Launched {
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.start("s1", "generation-2").await.unwrap();
    f.fake.take_calls();
    f.take_took();
    f.launch("s1")
}

#[tokio::test]
async fn a_start_that_comes_again_keeps_the_boot_of_its_generation() {
    let f = fixture();
    let boot = boot_of_a_start(&f).await;

    // The gateway sends the start of a sandbox in Starting again.
    f.start("s1", "generation-2").await.unwrap();
    let (calls, took) = (f.fake.take_calls(), f.take_took());
    assert_eq!(
        calls,
        ["GetActor s1", "GetActorEgressPolicy s1"],
        "an agent took {took:?}"
    );
    // No agent got a second launch, and the record, the route and the boot
    // are the ones of the first call.
    assert_eq!(took, Vec::<String>::new());
    assert_eq!(f.launch("s1"), boot);
    assert!(f.admits(&boot) && !f.pooled.withdrawn(&boot.route));
    assert_eq!(Some(f.fake.activation("s1")), boot.activation_uid);
    assert!(has(&f.get("s1").await, "Ready", "True"));
}

#[tokio::test]
async fn a_start_that_comes_again_after_a_restart_of_the_driver_keeps_its_boot() {
    let f = fixture();
    let boot = boot_of_a_start(&f).await;
    // The gateway restarts with the sandbox in Starting, and the driver
    // with it. The gateway then sends the start again.
    let again = f.again().await;
    f.fake.take_calls();
    again.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1"]
    );
    assert_eq!(again.launch("s1"), boot);
}

#[tokio::test]
async fn a_start_that_comes_again_writes_one_line_of_the_log() {
    let f = fixture();
    let boot = boot_of_a_start(&f).await;
    let (log, _guard) = log_from(tracing::Level::INFO);
    f.start("s1", "generation-2").await.unwrap();
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let (route, generation) = (&boot.route, &boot.generation);
    let line = format!(
        "the start came again: its boot goes on sandbox=s1 route={route} generation={generation}"
    );
    assert!(log.contains(&line), "{log}");
    // No line of a withdrawal or of a launch.
    assert_eq!(log.lines().count(), 1, "{log}");
}

/// `s1` runs the boot of a start of `generation-2`, and a start of that
/// generation that came again kept it. The launch of that boot.
async fn kept(f: &Fixture) -> Launched {
    let boot = boot_of_a_start(f).await;
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(f.launch("s1"), boot);
    f.fake.take_calls();
    boot
}

/// After `what`, a start of `generation` is a new start: it sends `first`,
/// when there is one, and a resume, and its boot has another launch than
/// `boot`.
async fn boots_again(
    f: &Fixture,
    boot: &Launched,
    what: &str,
    generation: &str,
    first: Option<&str>,
) {
    f.start("s1", generation).await.unwrap();
    let mut calls = vec!["GetActor s1", "GetActorEgressPolicy s1"];
    calls.extend(first);
    calls.push("ResumeActor s1");
    assert_eq!(f.fake.take_calls(), calls, "{what}");
    assert_ne!(f.launch("s1").route, boot.route, "{what}");
    f.took_one(generation);
}

#[tokio::test]
async fn a_start_after_the_boot_of_its_generation_ended_boots_again() {
    for (state, first) in [
        (ActorState::Crashed, Some("RevertActor s1")),
        // By Substrate, with no stop of the gateway.
        (ActorState::Suspended, None),
        (ActorState::Suspending, Some("SuspendActor s1")),
    ] {
        let f = fixture();
        let boot = kept(&f).await;
        f.fake.set_actor_state("s1", state);
        boots_again(&f, &boot, state.as_str_name(), "generation-2", first).await;
    }
    // A later start of the gateway, for an actor that runs.
    let (f, suspend) = (fixture(), Some("SuspendActor s1"));
    let boot = kept(&f).await;
    boots_again(&f, &boot, "a later generation", "generation-3", suspend).await;
}

/// `boots_again` for the generation of `boot` and an actor that runs.
async fn is_not_kept(f: &Fixture, boot: &Launched) {
    boots_again(f, boot, "", "generation-2", Some("SuspendActor s1")).await;
}

#[tokio::test]
async fn a_start_that_comes_again_keeps_no_later_boot_of_the_actor() {
    let f = fixture();
    let boot = kept(&f).await;
    // An operator's suspend and resume.
    a_later_boot(&f.fake);
    is_not_kept(&f, &boot).await;
}

#[tokio::test]
async fn a_start_that_comes_again_keeps_no_boot_of_a_launch_that_names_no_activation() {
    let f = fixture();
    let boot = kept(&f).await;
    f.names_no_activation();
    is_not_kept(&f, &boot).await;
}

#[tokio::test]
async fn a_start_that_comes_again_keeps_no_boot_for_a_read_that_names_no_activation() {
    let f = fixture();
    let boot = kept(&f).await;
    no_activation(&f.fake);
    is_not_kept(&f, &boot).await;
}

#[tokio::test]
async fn a_start_that_comes_again_keeps_no_boot_when_no_side_names_an_activation() {
    let f = fixture();
    let boot = kept(&f).await;
    f.names_no_activation();
    no_activation(&f.fake);
    is_not_kept(&f, &boot).await;
}

#[tokio::test]
async fn a_start_that_comes_again_keeps_no_boot_of_a_stopping_launch() {
    let f = fixture();
    let boot = kept(&f).await;
    // The process of a stop ended before the first call of the stop.
    drop(f.pooled.launches.stop("s1", "uid-1"));
    is_not_kept(&f, &boot).await;
}

#[tokio::test]
async fn a_start_that_comes_again_keeps_no_boot_of_a_retired_launch() {
    let f = fixture();
    let boot = kept(&f).await;
    let launches = &f.pooled.launches;
    launches.retire_launch("s1", &boot.route, "the boot failed");
    is_not_kept(&f, &boot).await;
}

#[tokio::test]
async fn a_start_that_comes_again_keeps_no_boot_with_a_stop_that_failed() {
    let f = fixture();
    let boot = kept(&f).await;
    // The suspend of a stop of the gateway failed, and the boot runs.
    f.fake.fail_next("SuspendActor", no_connection());
    f.stop("s1").await.unwrap_err();
    assert_eq!(f.launch("s1"), boot);
    f.fake.take_calls();
    is_not_kept(&f, &boot).await;
}

#[tokio::test]
async fn a_start_whose_suspend_fails_leaves_a_launch_that_names_no_activation_stopping() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.names_no_activation();
    let stopping = Launched {
        state: LaunchState::Stopping,
        ..launch.clone()
    };
    // The suspend of the start fails, and the actor runs. The launch does
    // not say which boot it is of: for the boot of the read, and for a
    // later one.
    for later in [false, true] {
        if later {
            a_later_boot(&f.fake);
        }
        f.fake.take_calls();
        f.fake.fail_next("SuspendActor", no_connection());
        let err = f.start("s1", "generation-2").await.unwrap_err();
        assert_eq!(err.code(), Code::Unavailable, "{later}");
        assert_eq!(
            f.fake.take_calls(),
            [
                "GetActor s1",
                "GetActorEgressPolicy s1",
                "SuspendActor s1",
                "GetActor s1"
            ],
            "{later}"
        );
        assert_eq!(f.launch("s1"), stopping, "{later}");
        assert!(
            !f.admits(&launch) && !f.pooled.withdrawn(&launch.route),
            "{later}"
        );
        // The stop of a start is no stop of the gateway.
        assert_eq!(f.mark(), None, "{later}");
    }
}

#[tokio::test]
async fn a_start_whose_suspend_fails_reads_no_actor_that_has_no_launch() {
    let f = fixture();
    f.driver.registry.put("s1", "name-of-s1").unwrap();
    f.fake
        .add_actor("s1", &template_name(), ActorState::Running);
    f.fake.fail_next("SuspendActor", no_connection());
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    // No launch waits for a read, and the stop of a start has no mark that
    // a read confirms.
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "SuspendActor s1"]
    );
    assert_eq!(f.mark(), None);
}

#[tokio::test(start_paused = true)]
async fn a_sandbox_whose_start_stops_the_boot_before_it_shows_a_stop_under_way() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let progress = ["Suspended", "False", "PodNotTerminated"];
    {
        // The suspend of the start has no answer yet.
        let _no_answer = f.fake.hold_next("SuspendActor");
        let start = f.start("s1", "generation-2");
        tokio::pin!(start);
        let wait = Duration::from_secs(5);
        tokio::time::timeout(wait, &mut start).await.unwrap_err();
        // The front refuses the route of the boot: the sandbox is not Ready.
        assert_eq!(f.launch("s1").state, LaunchState::Stopping);
        assert_eq!(rows(&f.get("s1").await), [progress]);
        // The gateway gives up the start.
    }
    // The actor runs still, and the launch stays `stopping`, also in the
    // process after this one, until a stop or a start.
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    let again = f.again().await;
    for f in [&f, &again] {
        assert_eq!(f.launch("s1").state, LaunchState::Stopping);
        assert_eq!(rows(&f.get("s1").await), [progress]);
    }
    again.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        rows(&again.get("s1").await),
        [["Ready", "True", "ContainerRunning"]]
    );
}

#[tokio::test]
async fn a_question_during_the_stop_of_a_start_gets_no_launch() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.take_took();
    // The agent of the boot that the start ends asks again.
    let (tickets, got) = (f.tickets.clone(), Arc::new(Mutex::new(None)));
    f.fake.before("SuspendActor", {
        let got = got.clone();
        move |_| *got.lock().unwrap() = Some(generation_of(&tickets, "s1"))
    });
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(*got.lock().unwrap(), Some(None));
    // The agent of the boot of the start took the launch.
    f.took_one("generation-2");
}

#[tokio::test]
async fn a_start_sends_no_call_to_a_later_actor_of_the_name_that_runs() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.take_took();
    // A later actor has the name, and it runs.
    f.fake
        .add_actor("s1", &template_name(), ActorState::Running);
    f.fake.take_calls();
    // The second start is one of the same record: the launch that the
    // first one ended still names the actor of the sandbox.
    for _ in 0..2 {
        let err = f.start("s1", "generation-2").await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                Code::FailedPrecondition,
                "the sandbox of s1 is of the actor with the uid uid-1, and the name has the actor with the uid uid-3"
            )
        );
        // The first read of the start shows the later actor: no other
        // call, and no launch for an agent.
        assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
        assert_eq!(f.state("s1"), Some(ActorState::Running));
        assert!(f.take_took().is_empty());
        // The boot of the launch is over, and the record keeps its actor.
        let kept = f.launch("s1");
        assert_eq!(
            (kept.state, kept.actor_uid.as_str(), kept.route.as_str()),
            (LaunchState::Retired, "uid-1", launch.route.as_str())
        );
        assert!(f.pooled.withdrawn(&launch.route));
    }
}

#[tokio::test]
async fn a_start_resumes_no_later_actor_of_the_name_that_is_suspended() {
    // The entry names the actor of the sandbox with a retired launch, or
    // with no launch. Each case also in a driver that starts again.
    for (launched, again) in [(true, false), (true, true), (false, false), (false, true)] {
        let case = format!("launched {launched}, again {again}");
        let f = fixture();
        if launched {
            f.create("s1").await.unwrap();
            f.stop("s1").await.unwrap();
            assert_eq!(f.launch("s1").state, LaunchState::Retired, "{case}");
        } else {
            // The create ended after CreateActor.
            f.fake.fail_next("GetActor", no_connection());
            f.create("s1").await.unwrap_err();
            assert_eq!(f.driver.registry.launch("s1"), None, "{case}");
        }
        f.take_took();
        // A start has only a resume for a suspended actor.
        f.fake
            .add_actor("s1", &template_name(), ActorState::Suspended);
        let later = if launched { "uid-3" } else { "uid-2" };
        let f = if again { f.again().await } else { f };
        let before = f.driver.registry.view("s1");
        assert_eq!(before.as_ref().unwrap().uid(), Some("uid-1"), "{case}");
        f.fake.take_calls();

        let err = f.start("s1", "generation-2").await.unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition, "{case}: {err}");
        assert_eq!(
            err.message(),
            format!(
                "the sandbox of s1 is of the actor with the uid uid-1, and the name has the actor with the uid {later}"
            ),
            "{case}"
        );
        assert_eq!(f.fake.take_calls(), ["GetActor s1"], "{case}");
        assert_eq!(f.state("s1"), Some(ActorState::Suspended), "{case}");
        assert!(f.take_took().is_empty(), "{case}");
        assert_eq!(f.driver.registry.view("s1"), before, "{case}");
    }
}

#[tokio::test]
async fn a_start_changes_no_record_for_a_read_that_names_no_uid() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    with_uid(&f.fake, "");
    let before = f.driver.registry.view("s1");
    f.fake.take_calls();
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(
        (err.code(), err.message()),
        (
            Code::Unavailable,
            "a read of actor s1 names no uid: the start sends no call for it"
        )
    );
    assert_eq!(f.fake.take_calls(), ["GetActor s1"]);
    assert_eq!(f.driver.registry.view("s1"), before);
}

#[tokio::test]
async fn a_start_resumes_no_actor_that_takes_the_name_after_its_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    // The ticket of a start is bound to the actor that it read.
    let t = template_name();
    f.fake.before("ResumeActor", move |fake| {
        fake.add_actor("s1", &t, ActorState::Suspended);
    });
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Aborted, "{err}");
    // One read after the resume that failed.
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "GetActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
}

#[tokio::test]
async fn a_start_of_an_actor_that_substrate_suspended_ends_the_instance_of_its_last_boot() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    // An operator's suspend, and no poll of a watch since.
    f.fake.set_actor_state("s1", ActorState::Suspended);
    let at_resume = Arc::new(Mutex::new(None));
    f.fake.before("ResumeActor", {
        let (seen, at_resume) = (seen_at(&f, &first.route), at_resume.clone());
        move |_| *at_resume.lock().unwrap() = Some(seen())
    });
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(
        *at_resume.lock().unwrap(),
        Some((LaunchState::Retired, true))
    );
    assert_ne!(f.launch("s1").route, first.route);
}

#[tokio::test]
async fn a_start_whose_launch_the_agent_did_not_take_fails() {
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
        "actor s1 runs, and its agent did not take the launch of this start"
    );

    f.start("s1", "generation-3").await.unwrap();
}

#[tokio::test]
async fn a_start_whose_resume_answer_is_lost_leaves_the_launch_of_an_actor_that_runs() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    f.take_took();
    // The agent took the launch, and the answer of the resume did not come.
    f.fake
        .lose_next_resume_answer(Status::unavailable("no connection"));
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(
        (err.code(), err.message()),
        (Code::Unavailable, "no connection")
    );
    // One read after the resume: the actor runs.
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "GetActor s1"
        ]
    );
    let generation = f.took_one("generation-2");
    let launch = f.launch("s1");
    assert_eq!(
        (launch.state, &launch.generation),
        (LaunchState::Launched, &generation)
    );
    assert!(f.admits(&launch));
    let withdrawals = f.pooled.supervision.controller().pool_withdrawals();
    assert_eq!(
        withdrawals.len(),
        1,
        "the route of the boot before the stop"
    );
    assert!(!f.pooled.withdrawn(&launch.route));
}

#[tokio::test]
async fn a_start_whose_resume_fails_ends_its_own_launch_when_the_actor_is_suspended() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    f.take_took();
    // The agent took the launch. The answer of the resume did not come, and
    // the actor is suspended again at the read after it.
    f.fake
        .lose_next_resume_answer(Status::unavailable("no connection"));
    f.fake.before("ResumeActor", |fake| {
        fake.before("GetActor", |fake| {
            fake.set_actor_state("s1", ActorState::Suspended);
        });
    });
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "GetActor s1"
        ]
    );
    let generation = f.took_one("generation-2");
    let launch = f.launch("s1");
    assert_eq!(
        (launch.state, &launch.generation),
        (LaunchState::Retired, &generation)
    );
    assert!(f.pooled.withdrawn(&launch.route));
}

#[tokio::test]
async fn a_start_whose_resume_fails_keeps_its_launch_when_the_read_after_it_fails() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.take_took();
    // The agent took the launch. The answer of the resume did not come, and
    // the read after it fails.
    let no_connection = || Status::unavailable("no connection");
    f.fake.lose_next_resume_answer(no_connection());
    f.fake.before("ResumeActor", move |fake| {
        fake.fail_next("GetActor", no_connection());
    });
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    let generation = f.took_one("generation-2");
    let launch = f.launch("s1");
    assert_eq!(
        (launch.state, &launch.generation),
        (LaunchState::Launched, &generation)
    );
    assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));
}

#[tokio::test]
async fn a_start_whose_resume_fails_keeps_its_launch_while_the_actor_resumes() {
    // What the next list of the actors shows.
    for listed in [ActorState::Running, ActorState::Crashed] {
        let f = fixture();
        f.create("s1").await.unwrap();
        f.stop("s1").await.unwrap();
        f.take_took();
        // The agent took the launch. The call of the resume ended at its
        // deadline, and Substrate has the actor RESUMING at the read after
        // it.
        f.fake
            .lose_next_resume_answer(Status::deadline_exceeded("deadline"));
        f.fake.before("ResumeActor", |fake| {
            fake.before("GetActor", |fake| {
                fake.set_actor_state("s1", ActorState::Resuming);
            });
        });
        let err = f.start("s1", "generation-2").await.unwrap_err();
        assert_eq!(err.code(), Code::DeadlineExceeded);
        let generation = f.took_one("generation-2");
        let launch = f.launch("s1");
        assert_eq!(
            (launch.state, &launch.generation),
            (LaunchState::Launched, &generation)
        );
        assert!(f.admits(&launch) && !f.pooled.withdrawn(&launch.route));

        // The launch stays while the actor runs, and it ends with the boot.
        let before = f.driver.registry.launches();
        let actor = crate::launches::tests::actor("s1", &launch.actor_uid, listed);
        f.pooled.launches.reconcile(&before, &[actor]);
        let over = listed == ActorState::Crashed;
        let state = if over {
            LaunchState::Retired
        } else {
            LaunchState::Launched
        };
        assert_eq!(f.launch("s1").state, state);
        assert_eq!(f.admits(&launch), !over);
        assert_eq!(f.pooled.withdrawn(&launch.route), over);
    }
}

#[tokio::test]
async fn a_failed_resume_of_a_second_start_leaves_the_launch_of_the_boot_that_goes_on() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    // For Substrate, the resume of the first start is under way still.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    f.fake
        .fail_next("ResumeActor", Status::unavailable("no connection"));
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(f.launch("s1"), first);
    assert!(!f.pooled.withdrawn(&first.route));
    // The actor runs on the launch of the first start.
    f.fake.set_actor_state("s1", ActorState::Running);
    assert!(f.admits(&first));
}

#[tokio::test]
async fn a_start_whose_resume_fails_leaves_a_launch_with_another_route() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    // For Substrate, the resume of the first start is under way still. The
    // resume of the second start fails, and the actor is suspended at the
    // read after it.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    f.fake.before("ResumeActor", |fake| {
        fake.set_actor_state("s1", ActorState::Suspended);
    });
    f.fake
        .fail_next("ResumeActor", Status::unavailable("no connection"));
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    // No agent took the launch of the second start. The registry has the
    // launch of the first one, which has another route: the next list of
    // the actors ends it.
    assert_eq!(f.launch("s1"), first);
    let withdrawals = f.pooled.supervision.controller().pool_withdrawals();
    assert!(withdrawals.is_empty(), "{withdrawals:?}");
}

#[tokio::test]
async fn a_start_with_a_ca_that_signs_nothing_sends_no_call_and_changes_no_record() {
    for state in [ActorState::Suspended, ActorState::Running] {
        let f = fixture_of_a_ca_that_ends();
        f.fake.add_actor("s1", &template_name(), state);
        assert!(no_ca(f.start("s1", "generation-2").await), "{state:?}");
        // No read, and no suspend of the actor that runs.
        assert!(f.fake.take_calls().is_empty(), "{state:?}");
        assert_eq!(f.state("s1"), Some(state));
        assert!(f.driver.registry.names().is_empty(), "{state:?}");
        assert_eq!(generation_of(&f.tickets, "s1"), None, "{state:?}");
    }
}

#[tokio::test]
async fn a_start_ends_no_boot_for_a_ca_that_signs_nothing_since_the_check_of_the_call() {
    // The CA ends in a day and an hour.
    let now = SystemTime::now();
    let clock = Arc::new(Mutex::new(now));
    let f = fixture_of(ca_until(now + 25 * HOUR), {
        let clock = clock.clone();
        move || *clock.lock().unwrap()
    });
    f.create("s1").await.unwrap();
    let launch = f.launch("s1");
    f.fake.take_calls();

    // Two hours go by in the first read of the start.
    f.fake.before("GetActor", move |_| {
        *clock.lock().unwrap() += 2 * HOUR;
    });
    assert!(no_ca(f.start("s1", "generation-2").await));
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert_eq!(f.launch("s1"), launch);
    assert!(f.admits(&launch));
    // The start made no ticket.
    assert_eq!(generation_of(&f.tickets, "s1"), None);
}

#[tokio::test]
async fn a_start_binds_the_activation_of_its_resume_to_its_launch() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    let made = f.fake.activation("s1");
    assert!(!made.is_empty());
    assert_eq!(first.activation_uid, Some(made));

    // The next start has another launch, and its resume makes another boot.
    f.start("s1", "generation-2").await.unwrap();
    let second = f.launch("s1");
    assert_eq!(second.activation_uid, Some(f.fake.activation("s1")));
    assert_ne!(second.activation_uid, first.activation_uid);
    assert_ne!(second.route, first.route);
    assert_eq!(second.state, LaunchState::Launched);
}

#[tokio::test(start_paused = true)]
async fn the_cause_of_a_boot_shows_until_the_next_start_and_the_next_boot_has_its_own() {
    use crate::registry::{Failed, Source};
    use crate::supervision::SUPERVISOR_FAILED;

    let f = fixture();
    f.create("s1").await.unwrap();
    // The instance of the boot of `launch`, which runs, ends with `error`.
    // The cause that the driver keeps for it.
    let ends = |launch: &Launched, error: &str, text: &str| {
        let error = error.to_string();
        f.pooled
            .report(launch, SandboxInstancePhaseReport::Failed { error });
        Failed {
            actor_uid: launch.actor_uid.clone(),
            route: launch.route.clone(),
            generation: launch.generation.clone(),
            text: text.to_string(),
            source: Source::Supervisor,
            activation: Some(f.fake.activation("s1")),
            owes: None,
            superseded: false,
        }
    };
    let kept = || f.driver.registry.view("s1").unwrap().failed;
    let ready = || async {
        let conditions = f.get("s1").await.status.unwrap().conditions;
        let [ready] = conditions.as_slice() else {
            panic!("{conditions:?}");
        };
        [
            ready.status.clone(),
            ready.reason.clone(),
            ready.message.clone(),
        ]
    };

    let refused = "image workspace validation failed: /srv";
    let first = ends(
        &f.launch("s1"),
        refused,
        WORKSPACE_VALIDATION_FAILED_MESSAGE,
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(kept(), Some(first.clone()));
    assert_eq!(
        ready().await,
        [
            "False",
            CONDITION_WORKSPACE_VALIDATION_FAILED,
            WORKSPACE_VALIDATION_FAILED_MESSAGE
        ]
    );

    // The gateway stops the sandbox: the stop acknowledges the cause.
    f.stop("s1").await.unwrap();
    stopped_with(&f.get("s1").await, WORKSPACE_VALIDATION_FAILED_MESSAGE);

    // The boot of the next start works: the record has no cause.
    f.start("s1", "generation-2").await.unwrap();
    assert_eq!(kept(), None);
    assert_eq!(ready().await[0], "True");

    // That boot fails: the cause is its own.
    let second = ends(&f.launch("s1"), "the token abc", SUPERVISOR_FAILED);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(kept(), Some(second));
    let failed = ["False", "SupervisorFailed", SUPERVISOR_FAILED];
    assert_eq!(ready().await, failed);
    // The stop was of the boot before it, and acknowledges no cause of this
    // one: an operator's suspend does not make the sandbox Stopped.
    f.fake.set_actor_state("s1", ActorState::Suspended);
    assert_eq!(ready().await, failed);
}

#[tokio::test]
async fn a_start_that_goes_on_with_the_resume_of_the_start_before_it_binds_no_activation() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The first start: its agent took the launch, the call of its resume
    // ended at its deadline, and Substrate has the actor RESUMING still.
    f.fake
        .lose_next_resume_answer(Status::deadline_exceeded("deadline"));
    f.fake.before("ResumeActor", |fake| {
        fake.before("GetActor", |fake| {
            fake.set_actor_state("s1", ActorState::Resuming);
        });
    });
    f.start("s1", "generation-2").await.unwrap_err();
    let first = f.launch("s1");
    assert_eq!(
        (first.state, &first.activation_uid),
        (LaunchState::Launched, &None)
    );

    // The second start reads RESUMING. The resume of the first start ends
    // before the one of the second: its answer says `resumed = false`, and
    // it has the actor with the activation of the boot of the first start.
    f.fake.before("ResumeActor", |fake| {
        fake.set_actor_state("s1", ActorState::Running);
    });
    let err = f.start("s1", "generation-3").await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert!(!f.fake.activation("s1").is_empty());
    assert_eq!(f.launch("s1"), first);
}

#[tokio::test]
async fn a_start_whose_last_resume_made_no_boot_binds_no_activation() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.take_took();
    // The first resume of the start made the boot, and the agent took the
    // launch. The driver got a lost claim in the place of its answer, and
    // sent the resume again: that one found the actor RUNNING.
    f.fake.lose_next_resume_answer(lost_claim());
    f.start("s1", "generation-2").await.unwrap();
    let generation = f.took_one("generation-2");
    let launch = f.launch("s1");
    assert_eq!(
        (launch.state, &launch.generation),
        (LaunchState::Launched, &generation)
    );
    assert!(!f.fake.activation("s1").is_empty());
    assert_eq!(launch.activation_uid, None);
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
    // One read after the resume that failed.
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "ResumeActor s1",
            "GetActor s1"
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
    // Two reads, the resumes, and one read after the last of them.
    assert_eq!(f.fake.take_calls().len(), 64);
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
    let launches = f.pooled.launches.clone();
    f.fake.before("ResumeActor", move |_| {
        let text = "the sandbox container: no child";
        assert_eq!(reported(&launches, None, text), Reported::First);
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

/// The agent takes the launch of each boot, and its child ends at the next
/// one. The agent lets the wakeup end when the driver has its report,
/// `text`. The generation of that boot.
fn a_child_ends_at_the_next_boot(f: &Fixture, text: &'static str) -> Arc<Mutex<Option<String>>> {
    let (launches, tickets) = (f.pooled.launches.clone(), f.tickets.clone());
    let ended = Arc::new(Mutex::new(None));
    f.fake.at_wakeup({
        let ended = ended.clone();
        move |name, uid| {
            let (launches, tickets, ended) = (launches.clone(), tickets.clone(), ended.clone());
            async move {
                let generation = agent(&launches, &tickets, &name, &uid).await;
                let mut ended = ended.lock().unwrap();
                if let (Some(generation), None) = (generation, &*ended) {
                    let reported = reported(&launches, Some(&generation), text);
                    assert_eq!(reported, Reported::First);
                    *ended = Some(generation);
                }
            }
        }
    });
    ended
}

#[tokio::test]
async fn the_report_of_a_start_is_in_the_registry_and_ends_its_launch_before_the_answer() {
    const TEXT: &str = "the sandbox container: the child ended";
    for asks in [true, false] {
        let f = fixture();
        f.create("s1").await.unwrap();
        f.stop("s1").await.unwrap();
        let before = f.driver.registry.view("s1").unwrap();
        assert!(before.stop.is_some());
        // What the registry has and what the pool stops when the agent
        // has the answer to its report. The registry wrote no cause the
        // first time.
        let at_answer = Arc::new(Mutex::new(None));
        let blocked = f._dir.path().join("sandboxes/s1.json.tmp");
        f.fake.at_wakeup({
            let (launches, tickets) = (f.pooled.launches.clone(), f.tickets.clone());
            let (supervision, at_answer) = (f.pooled.supervision.clone(), at_answer.clone());
            move |name, uid| {
                let (launches, tickets) = (launches.clone(), tickets.clone());
                let (supervision, at_answer) = (supervision.clone(), at_answer.clone());
                let blocked = blocked.clone();
                async move {
                    let generation = match asks {
                        true => agent(&launches, &tickets, &name, &uid).await,
                        false => None,
                    };
                    std::fs::create_dir(&blocked).unwrap();
                    let unkept = reported(&launches, generation.as_deref(), TEXT);
                    assert_eq!(unkept, Reported::Unkept);
                    assert_eq!(tickets.failed(&name, &uid), None);
                    assert_eq!(cause_of(&launches), None);
                    std::fs::remove_dir(&blocked).unwrap();
                    let first = reported(&launches, generation.as_deref(), TEXT);
                    assert_eq!(first, Reported::First);
                    let view = launches.registry.view("s1").unwrap();
                    let withdrawals = supervision.controller().pool_withdrawals();
                    *at_answer.lock().unwrap() = Some((view, withdrawals));
                }
            }
        });
        f.start("s1", "generation-2").await.unwrap_err();
        let (view, withdrawals) = at_answer.lock().unwrap().take().unwrap();
        let launch = view.launch.clone().unwrap();
        let failed = view.failed.clone().unwrap();
        assert!(failed.generation.starts_with("generation-2-"), "{asks}");
        let cause = Failed {
            actor_uid: "uid-1".to_string(),
            route: failed.route.clone(),
            generation: failed.generation.clone(),
            text: TEXT.to_string(),
            source: Source::Agent,
            activation: None,
            owes: None,
            superseded: false,
        };
        assert_eq!(failed, cause, "{asks}");
        // The cause ends an older stop.
        assert_eq!(view.stop, None, "{asks}");
        if asks {
            // The launch of the start is over, and the pool stops its
            // instance.
            let of_start = (launch.route == cause.route, &launch.generation);
            assert_eq!(of_start, (true, &cause.generation));
            assert_eq!(launch.state, LaunchState::Retired);
            assert!(withdrawals.contains(&launch.route));
        } else {
            // The start has no launch: the one before it is as it was.
            assert_eq!(Some(launch), before.launch);
            assert!(!withdrawals.contains(&cause.route));
        }
    }
}

/// The cause that the registry of `launches` has for `s1`.
fn cause_of(launches: &Launches) -> Option<Failed> {
    launches.registry.view("s1").unwrap().failed
}

#[tokio::test]
async fn a_start_with_a_report_fails_and_frees_the_worker() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.take_calls();
    let text = "the sandbox container: the child ended";
    let ended = a_child_ends_at_the_next_boot(&f, text);
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.message(),
        "actor s1 had no child in a container, and that boot is over; an agent reported: the sandbox container: the child ended"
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
    // The pool ends the instance of the start that failed.
    let failed = f.launch("s1");
    assert_eq!(failed.state, LaunchState::Retired);
    assert!(failed.generation.starts_with("generation-2-"));
    assert!(f.pooled.withdrawn(&failed.route));

    // A later start has other keys. An agent of the boot that ended says
    // its report again while the resume of that start runs: the report is
    // not the one of that start.
    let launches = f.pooled.launches.clone();
    f.fake.before("ResumeActor", move |_| {
        let generation = ended.lock().unwrap().clone().unwrap();
        let reported = reported(&launches, Some(&generation), text);
        assert_eq!(reported, Reported::NoBoot);
    });
    f.start("s1", "generation-3").await.unwrap();
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_start_that_works_leaves_no_cause_and_a_report_after_it_is_the_one_of_its_boot() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    let failed = || f.driver.registry.view("s1").unwrap().failed;
    // The first start fails with the report of its agent.
    let text = "the sandbox container: the child ended";
    let ended = a_child_ends_at_the_next_boot(&f, text);
    f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(Some(failed().unwrap().generation), *ended.lock().unwrap());

    // The second start works: the entry has no cause and no stop.
    f.start("s1", "generation-3").await.unwrap();
    let view = f.driver.registry.view("s1").unwrap();
    assert_eq!((view.failed, view.stop), (None, None));
    assert!(has(&f.get("s1").await, "Ready", "True"));

    // The agent of the boot that runs reports after that start: the boot
    // ends, and the driver suspends its actor.
    let launch = f.launch("s1");
    f.fake.take_calls();
    let generation = Some(launch.generation.as_str());
    let reported = reported(&f.pooled.launches, generation, text);
    assert_eq!(reported, Reported::First);
    let cause = failed().unwrap();
    assert_eq!(Some(cause.generation.as_str()), generation);
    assert_eq!(
        (cause.source, cause.owes),
        (Source::Agent, Some(Owed::Suspend))
    );
    assert!(f.is_over(&launch));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "SuspendActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(failed().unwrap().owes, None);
}

#[tokio::test]
async fn a_start_with_a_report_says_so_when_the_revert_fails() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    a_child_ends_at_the_next_boot(&f, "the sandbox container: the child ended");
    f.fake
        .fail_next("RevertActor", Status::unavailable("no connection"));
    // The launch of the start, as the registry has it when the revert begins.
    let at_revert = Arc::new(Mutex::new(None));
    f.fake.before("RevertActor", {
        let (registry, at_revert) = (f.driver.registry.clone(), at_revert.clone());
        move |_| *at_revert.lock().unwrap() = registry.launch("s1")
    });
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.message(),
        "actor s1 runs with no child in a container; an agent reported: the sandbox container: the child ended; the driver did not revert it, and tries again"
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    // The agent took the launch before its report, which ended it: the
    // record names the boot of the start, from before the revert.
    let failed = f.launch("s1");
    assert_eq!(failed.state, LaunchState::Retired);
    assert_eq!(failed.activation_uid, Some(f.fake.activation("s1")));
    let at_revert = at_revert.lock().unwrap().take().unwrap();
    assert_eq!(at_revert, failed);
}

#[tokio::test]
async fn the_revert_of_a_start_with_a_report_is_owed_in_the_registry_before_its_call() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    a_child_ends_at_the_next_boot(&f, "the sandbox container: the child ended");
    let failed = {
        let registry = f.driver.registry.clone();
        move || registry.view("s1").unwrap().failed.unwrap()
    };
    // What the driver owes when the revert begins, and if it is for the
    // boot that the actor runs then.
    let at_revert = Arc::new(Mutex::new(None));
    f.fake.before("RevertActor", {
        let (failed, at_revert) = (failed.clone(), at_revert.clone());
        move |fake| {
            let failed = failed();
            let of_boot = failed.activation == Some(fake.activation("s1"));
            *at_revert.lock().unwrap() = Some((failed.owes, of_boot));
        }
    });
    f.start("s1", "generation-2").await.unwrap_err();
    let at_revert = at_revert.lock().unwrap().take();
    assert_eq!(at_revert, Some((Some(Owed::Revert), true)));
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(failed().owes, None);
}

#[tokio::test]
async fn a_start_with_a_report_reverts_no_later_boot_of_its_actor() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    a_child_ends_at_the_next_boot(&f, "the sandbox container: the child ended");
    // The boot of the start ends, and the actor runs another one, before
    // the read that the revert follows.
    f.fake.before("ResumeActor", |fake| {
        fake.before("GetActor", |fake| {
            fake.set_actor_state("s1", ActorState::Suspended);
            fake.set_actor_state("s1", ActorState::Running);
        });
    });
    f.fake.take_calls();
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        f.fake.take_calls(),
        [
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "GetActor s1"
        ]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    let failed = f.driver.registry.view("s1").unwrap().failed.unwrap();
    assert_eq!(failed.owes, None);
    assert_ne!(failed.activation, Some(f.fake.activation("s1")));
}

#[tokio::test]
async fn a_start_with_a_report_reverts_no_boot_that_its_resume_did_not_make() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // Another caller resumes the actor before the resume of the start, and
    // a container of that boot can start no child.
    let launches = f.pooled.launches.clone();
    f.fake.before("ResumeActor", move |fake| {
        fake.set_actor_state("s1", ActorState::Running);
        let text = "the sandbox container: not root";
        assert_eq!(reported(&launches, None, text), Reported::First);
    });
    f.fake.take_calls();
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.message(),
        "actor s1 runs with no child in a container; an agent reported: the sandbox container: not root; the driver reverts no boot: the resume made no boot"
    );
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test(start_paused = true)]
async fn the_revert_that_a_start_owes_goes_again_after_a_call_that_failed() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    a_child_ends_at_the_next_boot(&f, "the sandbox container: the child ended");
    f.fake
        .fail_next("RevertActor", Status::unavailable("no connection"));
    f.start("s1", "generation-2").await.unwrap_err();
    let owes = || f.driver.registry.view("s1").unwrap().failed.unwrap().owes;
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert_eq!(owes(), Some(Owed::Revert));
    f.fake.take_calls();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(f.fake.take_calls(), ["GetActor s1", "RevertActor s1"]);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    assert_eq!(owes(), None);
}

#[tokio::test]
async fn a_start_whose_debt_the_registry_does_not_write_sends_no_revert() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    // The registry has the report of the agent of the next boot, and writes
    // no record of s1 from then on.
    let no_file = f._dir.path().join("sandboxes/s1.json.tmp");
    f.fake.at_wakeup({
        let (launches, tickets) = (f.pooled.launches.clone(), f.tickets.clone());
        move |name, uid| {
            let (launches, tickets) = (launches.clone(), tickets.clone());
            let no_file = no_file.clone();
            async move {
                let generation = agent(&launches, &tickets, &name, &uid).await.unwrap();
                let text = "the sandbox container: the child ended";
                let reported = reported(&launches, Some(&generation), text);
                assert_eq!(reported, Reported::First);
                std::fs::create_dir(no_file).unwrap();
            }
        }
    });
    f.fake.take_calls();
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    let begins = "actor s1 runs with no child in a container; an agent reported: the sandbox container: the child ended; the driver reverts no boot: the driver did not keep its debt: ";
    assert!(err.message().starts_with(begins), "{}", err.message());
    assert_eq!(
        f.fake.take_calls(),
        ["GetActor s1", "GetActorEgressPolicy s1", "ResumeActor s1"]
    );
    assert_eq!(f.state("s1"), Some(ActorState::Running));
}

#[tokio::test]
async fn a_start_is_ok_when_the_registry_does_not_write_the_activation_of_its_boot() {
    let f = fixture();
    // The agent took the launch. From then on the registry writes no record
    // of s1: a directory has the name of the file that a write makes first.
    let no_file = f._dir.path().join("sandboxes/s1.json.tmp");
    f.fake.at_wakeup({
        let (launches, tickets) = (f.pooled.launches.clone(), f.tickets.clone());
        move |name, uid| {
            let (launches, tickets) = (launches.clone(), tickets.clone());
            let no_file = no_file.clone();
            async move {
                agent(&launches, &tickets, &name, &uid).await.unwrap();
                std::fs::create_dir(no_file).unwrap();
            }
        }
    });
    f.create("s1").await.unwrap();
    assert_eq!(f.state("s1"), Some(ActorState::Running));
    assert!(!f.fake.activation("s1").is_empty());
    let launch = f.launch("s1");
    assert_eq!(
        (launch.state, &launch.activation_uid),
        (LaunchState::Launched, &None)
    );
    assert!(f.admits(&launch));
    // A driver that starts again reads the same record.
    let opened = Registry::open(f._dir.path().join("sandboxes")).unwrap();
    assert_eq!(opened.launch("s1"), Some(launch));
}

#[tokio::test]
async fn a_start_with_a_report_leaves_a_launch_with_another_route() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let first = f.launch("s1");
    // For Substrate, the resume of the first start is under way still. A
    // container of the boot of the second start can start no child: its
    // agent takes no launch.
    f.fake.set_actor_state("s1", ActorState::Resuming);
    let launches = f.pooled.launches.clone();
    f.fake.before("ResumeActor", move |_| {
        let text = "the sandbox container: not root";
        assert_eq!(reported(&launches, None, text), Reported::First);
    });
    let err = f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    // The registry has the launch of the first start, which has another
    // route: the next list of the actors ends it.
    assert_eq!(f.launch("s1"), first);
    let withdrawals = f.pooled.supervision.controller().pool_withdrawals();
    assert!(withdrawals.is_empty(), "{withdrawals:?}");
}

#[tokio::test]
async fn a_start_whose_launch_the_pool_does_not_take_fails_with_the_cause() {
    let f = fixture();
    let refuse = &f.pooled.placement.refuse;
    *refuse.lock().unwrap() = Some("no member has room".to_string());
    let err = f.create("s1").await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(
        err.message(),
        "actor s1 had no child in a container, and that boot is over; an agent reported: the supervisor pool did not take the sandbox: no member has room"
    );
    assert_eq!(f.state("s1"), Some(ActorState::Suspended));
    let launch = f.launch("s1");
    assert_eq!(launch.state, LaunchState::Retired);
    // No agent took the launch: its record names no boot.
    assert_eq!(launch.activation_uid, None);
    assert!(f.pooled.withdrawn(&launch.route));
    let controller = f.pooled.supervision.controller();
    assert!(controller.assignment(&launch.route).is_none());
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

type Call<'a> = std::pin::Pin<Box<dyn Future<Output = Result<(), Status>> + 'a>>;

#[tokio::test(start_paused = true)]
async fn the_calls_of_a_sandbox_have_their_turn_in_the_order_in_which_they_began_to_wait() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.take_took();
    let mut notices = f.driver.notices.subscribe();
    f.fake.hang_next_resume();
    let mut first: Call = Box::pin(f.start("s1", "generation-2"));
    // The first start waits in its resume.
    let wait = Duration::from_secs(5);
    tokio::time::timeout(wait, &mut first).await.unwrap_err();
    f.fake.take_calls();

    // Each call of the sandbox waits for its turn, and sends nothing.
    let mut waiters: Vec<Call> = vec![
        Box::pin(f.create("s1")),
        Box::pin(f.start("s1", "generation-3")),
        Box::pin(f.stop("s1")),
        Box::pin(f.start("s1", "generation-4")),
        Box::pin(async { f.delete("s1").await.map(drop) }),
    ];
    for waiter in &mut waiters {
        tokio::time::timeout(wait, waiter).await.unwrap_err();
    }
    assert!(f.fake.take_calls().is_empty());
    assert!(notices.try_recv().is_err());
    // The agent of the boot gets the launch of the first start.
    let generation = generation_of(&f.tickets, "s1").unwrap();
    assert!(generation.starts_with("generation-2-"), "{generation}");

    // The gateway gives up the second start, and then the first one. The
    // other calls go on in their order, whichever of them the test polls
    // first. Each one acts on the sandbox as the call before it left it.
    drop(waiters.remove(1));
    drop(first);
    let [create, stop, start, delete] = waiters.try_into().ok().unwrap();
    let ended = async { tokio::join!(delete, start, stop, create) };
    let ended = tokio::time::timeout(Duration::from_secs(60), ended).await;
    let ended = ended.expect("each call gets its turn");
    assert!(
        matches!(ended, (Ok(()), Ok(()), Ok(()), Ok(()))),
        "{ended:?}"
    );
    let t = template_name();
    assert_eq!(
        f.fake.take_calls(),
        [
            format!("CreateActorTemplate {t}").as_str(),
            "GetActor s1",
            "GetActor s1",
            "CreateActorEgressPolicy s1",
            "GetActorEgressPolicy s1",
            "UpdateActorEgressPolicy s1",
            "ResumeActor s1",
            "GetActor s1",
            "SuspendActor s1",
            "GetActor s1",
            "GetActorEgressPolicy s1",
            "ResumeActor s1",
            "DeleteActor s1"
        ]
    );
    let took = f.take_took();
    let [again, later] = took.as_slice() else {
        panic!("not two launches: {took:?}");
    };
    assert!(again.starts_with("s1 generation-1-"), "{again}");
    assert!(later.starts_with("s1 generation-4-"), "{later}");
}

#[tokio::test(start_paused = true)]
async fn a_start_in_its_resume_holds_no_other_sandbox_and_no_question_of_its_agent() {
    let f = fixture();
    f.create("s1").await.unwrap();
    f.stop("s1").await.unwrap();
    f.fake.hang_next_resume();
    let first = f.start("s1", "generation-2");
    tokio::pin!(first);
    let wait = Duration::from_secs(5);
    tokio::time::timeout(wait, &mut first).await.unwrap_err();

    // Another sandbox has its own turn.
    let other = tokio::time::timeout(wait, f.create("s2")).await;
    other.unwrap().unwrap();
    // The agent of the boot asks during the resume, and the pool gets the
    // launch of the start.
    let asked = agent(&f.pooled.launches, &f.tickets, "s1", "uid-1");
    let generation = tokio::time::timeout(wait, asked).await.unwrap().unwrap();
    assert!(generation.starts_with("generation-2-"), "{generation}");
    assert_eq!(f.launch("s1").state, LaunchState::Launched);
}

#[tokio::test]
async fn a_running_sandbox_whose_agent_reports_no_child_is_not_ready_until_its_next_start() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let generation = f.took_one("generation-1");
    // No start is under way: the report is the one of the boot that runs.
    let report = {
        let launches = f.pooled.launches.clone();
        move || {
            let text = "the sandbox container: the child ended";
            reported(&launches, Some(&generation), text)
        }
    };
    assert_eq!(report(), Reported::First);
    assert_eq!(report(), Reported::Known);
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
        message.contains("the sandbox container: the child ended"),
        "{message}"
    );

    f.stop("s1").await.unwrap();
    // The agent of the boot before the stop says it again, late.
    f.fake.before("ResumeActor", move |_| {
        assert_eq!(report(), Reported::NoBoot)
    });
    f.start("s1", "generation-2").await.unwrap();
    assert!(has(&get().await, "Ready", "True"));
}

#[tokio::test]
async fn a_sandbox_is_of_the_actor_and_the_view_of_one_read() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let read = |fake: &FakeControl| {
        let mut actor = None;
        fake.edit_actor("s1", |now| actor = Some(now.clone()));
        actor.unwrap()
    };
    // A read of the first boot: the actor runs, and the sandbox has no cause.
    let (actor, view) = (read(&f.fake), f.driver.registry.view("s1"));
    f.stop("s1").await.unwrap();
    let text = "the sandbox container: the child ended";
    a_child_ends_at_the_next_boot(&f, text);
    // The ticket of the next start has the report of its agent when that
    // start reverts the actor.
    let (registry, tickets) = (f.driver.registry.clone(), f.tickets.clone());
    let at_revert = Arc::new(Mutex::new(None));
    f.fake.before("RevertActor", {
        let at_revert = at_revert.clone();
        move |fake| {
            assert_eq!(tickets.failed("s1", "uid-1").as_deref(), Some(text));
            let before = actor_to_driver_sandbox(&actor, view.as_ref());
            let now = actor_to_driver_sandbox(&read(fake), registry.view("s1").as_ref());
            *at_revert.lock().unwrap() = Some((before, now));
        }
    });
    f.start("s1", "generation-2").await.unwrap_err();
    let (before, now) = at_revert.lock().unwrap().take().unwrap();
    assert!(has(&before, "Ready", "True"), "{before:?}");
    let conditions = &now.status.as_ref().unwrap().conditions;
    let [cause] = conditions.as_slice() else {
        panic!("{conditions:?}");
    };
    let row = (cause.r#type.as_str(), cause.status.as_str());
    assert_eq!(row, ("Ready", "False"));
    assert_eq!(
        (cause.reason.as_str(), cause.message.as_str()),
        ("NoChild", text)
    );
}

#[tokio::test]
async fn a_report_of_the_boot_that_a_start_ends_comes_again_until_that_boot_is_over() {
    let f = fixture();
    f.create("s1").await.unwrap();
    let generation = f.took_one("generation-1");
    // The agent of the boot that runs says that its child ended, right
    // before a call of the next start.
    let child_ended = {
        let launches = f.pooled.launches.clone();
        move || reported(&launches, Some(&generation), "the child ended")
    };
    let at = Arc::new(Mutex::new(Vec::new()));
    let report_before = |rpc: &'static str| {
        let (child_ended, at) = (child_ended.clone(), at.clone());
        f.fake
            .before(rpc, move |_| at.lock().unwrap().push(child_ended()));
    };
    let took = || std::mem::take(&mut *at.lock().unwrap());

    // The suspend of the start fails, and the boot runs on: its agent says
    // the report again, and the driver keeps it then.
    report_before("SuspendActor");
    f.fake
        .fail_next("SuspendActor", Status::unavailable("no connection"));
    f.start("s1", "generation-2").await.unwrap_err();
    assert_eq!(took(), [Reported::Stopping]);
    assert_eq!(f.tickets.failed("s1", "uid-1"), None);
    assert_eq!(f.launch("s1").state, LaunchState::Launched);
    assert_eq!(child_ended(), Reported::First);

    // The next start ends the boot. The report is of no boot then, and it
    // is not the one of the start.
    report_before("SuspendActor");
    report_before("ResumeActor");
    f.start("s1", "generation-3").await.unwrap();
    assert_eq!(took(), [Reported::Stopping, Reported::NoBoot]);
    assert_eq!(f.tickets.failed("s1", "uid-1"), None);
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
