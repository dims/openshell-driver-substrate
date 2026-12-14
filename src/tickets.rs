// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver holds for the agent of each actor: the launch of a start
//! that is under way, and why the container has no child. All of it is in
//! memory. A start has an end, so a ticket needs no clock: the driver puts
//! it before the calls of the start, and it ends when they return or the
//! start is cancelled. An actor has one start at a time.
//!
//! The first question of a boot takes the launch of the ticket and names
//! the directory that the workload starts in and the key of the agent's TLS
//! client. The ticket keeps both, and each question of the boot gets the
//! result of that one launch.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio::sync::watch;
use wire::Manifest;

use crate::plan::Launch;

#[derive(Default)]
pub struct Tickets {
    /// By actor name.
    actors: Mutex<HashMap<String, Actor>>,
}

struct Actor {
    /// A token of an earlier actor of the name gets nothing.
    uid: String,
    ticket: Option<Ticket>,
    /// The first report since the last start.
    failed: Option<String>,
}

struct Ticket {
    launch: Launch,
    /// The boot of the start is the next one of the actor: the calls of
    /// the start that end the boot before it returned.
    armed: bool,
    boot: Option<Boot>,
}

/// What the first question of a boot named, and the launch that it began.
struct Boot {
    workdir: String,
    tls_spki: String,
    outcome: watch::Receiver<Outcome>,
}

/// The manifest of a boot, or what `Tickets::launch_failed` did with the
/// reason that it has none. Nothing while the launch of the boot is under
/// way.
pub type Outcome = Option<Result<Manifest, Reported>>;

/// A start under way. Its ticket ends at the drop.
#[must_use]
pub struct Start<'a> {
    tickets: &'a Tickets,
    name: String,
    generation: String,
}

impl Start<'_> {
    /// The next boot of the actor is the one of this start: its agent gets
    /// the launch from now on.
    pub fn arm(&self) {
        let mut actors = self.tickets.lock();
        let ticket = actors.get_mut(&self.name).and_then(|a| a.ticket.as_mut());
        if let Some(ticket) = ticket.filter(|t| t.launch.generation == self.generation) {
            ticket.armed = true;
        }
    }

    /// The agent of the boot asked, and the launch of this start has its
    /// manifest.
    pub fn taken(&self) -> bool {
        let actors = self.tickets.lock();
        let ticket = actors.get(&self.name).and_then(|a| a.ticket.as_ref());
        ticket
            .filter(|ticket| ticket.launch.generation == self.generation)
            .and_then(|ticket| ticket.boot.as_ref())
            .is_some_and(|boot| matches!(*boot.outcome.borrow(), Some(Ok(_))))
    }
}

impl Drop for Start<'_> {
    fn drop(&mut self) {
        if let Some(actor) = self.tickets.lock().get_mut(&self.name) {
            // A later actor of the name has its own ticket.
            actor
                .ticket
                .take_if(|ticket| ticket.launch.generation == self.generation);
        }
    }
}

/// Why a start got no ticket.
#[derive(Debug, PartialEq, Eq)]
pub enum NoStart {
    /// Another start of the actor is under way: its agent would get the
    /// launches of two starts.
    Busy,
    /// What the start read of the actor is true no more.
    Stale,
}

/// What the driver did with a report of an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reported {
    /// It is the first since the last start: the reason that the driver
    /// shows for the sandbox.
    First,
    /// The driver has a report of this start, or the report is of the boot
    /// before it.
    Known,
    /// The report is of no start that is under way.
    NoBoot,
    /// The token is of another actor of the name.
    OtherActor,
}

#[derive(Debug)]
pub enum Answer {
    /// The first question of the boot: the one that asks begins the launch
    /// and sends its result.
    First {
        launch: Box<Launch>,
        outcome: watch::Sender<Outcome>,
    },
    /// A later question of the boot, with the same directory and key: the
    /// result of the launch of the first one comes here.
    Known(watch::Receiver<Outcome>),
    /// No start of the actor is under way, or the boot of the start did
    /// not begin yet.
    NoTicket,
    /// The token is of another actor of the name.
    OtherActor,
    Refused(&'static str),
}

pub(crate) const NO_CHILD: &str = "a container of this start has no child";
pub(crate) const OTHER_QUESTION: &str =
    "the first question of this boot named another working directory or key";

impl Tickets {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Actor>> {
        self.actors.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A start of the actor is under way with `launch`, until the drop of
    /// what this returns. `still` says that what the start read of the
    /// actor is true still. It runs with the lock of the tickets, as the
    /// change of `while_held`. A start that gets no ticket changes nothing
    /// here: the report of the actor stays.
    pub fn put(
        &self,
        name: &str,
        uid: &str,
        launch: Launch,
        still: impl FnOnce() -> bool,
    ) -> Result<Start<'_>, NoStart> {
        let mut actors = self.lock();
        if actors.get(name).is_some_and(|actor| actor.ticket.is_some()) {
            return Err(NoStart::Busy);
        }
        if !still() {
            return Err(NoStart::Stale);
        }
        let start = Start {
            tickets: self,
            name: name.to_string(),
            generation: launch.generation.clone(),
        };
        let actor = Actor {
            uid: uid.to_string(),
            ticket: Some(Ticket {
                launch,
                armed: false,
                boot: None,
            }),
            failed: None,
        };
        actors.insert(name.to_string(), actor);
        Ok(start)
    }

    /// The actor is deleted.
    pub fn forget(&self, name: &str) {
        self.lock().remove(name);
    }

    /// The answer to the agent of the actor, which asks for its manifest.
    /// Its workload starts in `workdir`, and `tls_spki` names the key of its
    /// TLS client.
    pub fn ask(&self, name: &str, uid: &str, workdir: &str, tls_spki: &str) -> Answer {
        let mut actors = self.lock();
        let Some(actor) = actors.get_mut(name) else {
            return Answer::NoTicket;
        };
        if actor.uid != uid {
            return Answer::OtherActor;
        }
        let Some(ticket) = actor.ticket.as_mut().filter(|ticket| ticket.armed) else {
            return Answer::NoTicket;
        };
        // One start is one try: its tokens are in a process that ended.
        if actor.failed.is_some() {
            return Answer::Refused(NO_CHILD);
        }
        match &ticket.boot {
            Some(boot) if boot.workdir == workdir && boot.tls_spki == tls_spki => {
                Answer::Known(boot.outcome.clone())
            }
            Some(_) => Answer::Refused(OTHER_QUESTION),
            None => {
                let (sender, outcome) = watch::channel(None);
                ticket.boot = Some(Boot {
                    workdir: workdir.to_string(),
                    tls_spki: tls_spki.to_string(),
                    outcome,
                });
                Answer::First {
                    launch: Box::new(ticket.launch.clone()),
                    outcome: sender,
                }
            }
        }
    }

    /// Runs `change` while the start of the actor `(name, uid)` with the
    /// launch `generation` is under way, and no agent reported a container
    /// with no child: no start of the actor begins or ends during it.
    /// Nothing, and no run, at any other time.
    ///
    /// `change` runs with the lock of the tickets. `Launches::launch` writes
    /// the registry in it, and withdraws a route, which takes the locks of
    /// the controller of the supervisor pool. The lock of the tickets is
    /// the first of them: no call of the registry or of that controller
    /// asks the tickets.
    pub fn while_held<T>(
        &self,
        name: &str,
        uid: &str,
        generation: &str,
        change: impl FnOnce() -> T,
    ) -> Option<T> {
        let actors = self.lock();
        let held = actors.get(name).is_some_and(|actor| {
            let ticket = actor.ticket.as_ref();
            actor.uid == uid
                && actor.failed.is_none()
                && ticket.is_some_and(|ticket| ticket.launch.generation == generation)
        });
        held.then(change)
    }

    /// A container of the actor has no child: the one of generation `about`
    /// ended or did not start, or the container can start none.
    pub fn report(&self, name: &str, uid: &str, about: Option<&str>, text: String) -> Reported {
        let mut actors = self.lock();
        let actor = actors.entry(name.to_string()).or_insert_with(|| Actor {
            uid: uid.to_string(),
            ticket: None,
            failed: None,
        });
        if actor.uid != uid {
            return Reported::OtherActor;
        }
        // An agent of the boot before this start says again, each 30 s,
        // what ended there.
        let earlier = actor
            .ticket
            .as_ref()
            .is_some_and(|ticket| about.is_some_and(|about| about != ticket.launch.generation));
        if earlier || actor.failed.is_some() {
            return Reported::Known;
        }
        actor.failed = Some(text);
        Reported::First
    }

    /// The launch `launch` of a boot of the actor `(name, uid)` gave no
    /// manifest: the report of its start, while that start is under way.
    /// A launch that comes back after its start is no report of a later
    /// start of the actor, and makes no entry for a name that the driver
    /// forgot.
    pub fn launch_failed(&self, name: &str, uid: &str, launch: &Launch, text: String) -> Reported {
        let mut actors = self.lock();
        let own = |ticket: &Ticket| {
            ticket.launch.generation == launch.generation && ticket.launch.route == launch.route
        };
        let actor = actors
            .get_mut(name)
            .filter(|actor| actor.uid == uid && actor.ticket.as_ref().is_some_and(own));
        let Some(actor) = actor else {
            return Reported::NoBoot;
        };
        if actor.failed.is_some() {
            return Reported::Known;
        }
        actor.failed = Some(text);
        Reported::First
    }

    /// Why a container of the actor has no child, when an agent said so
    /// after the last start began.
    #[must_use]
    pub fn failed(&self, name: &str, uid: &str) -> Option<String> {
        let actors = self.lock();
        let actor = actors.get(name).filter(|actor| actor.uid == uid)?;
        actor.failed.clone()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::plan::tests::launch_of;

    pub(crate) fn manifest(generation: &str, program: &str) -> Manifest {
        Manifest {
            generation: generation.to_string(),
            files: Vec::new(),
            env: BTreeMap::new(),
            argv: vec![program.to_string()],
            wait_listen: None,
            relay: None,
        }
    }

    /// A launch of the sandbox `a` for the gateway's generation.
    pub(crate) fn launch(generation: &str) -> Launch {
        launch_of("a", generation)
    }

    const SPKI: &str = "the key of a TLS client";

    impl Tickets {
        /// The question of the agent of the actor `a` of uid `uid`. Its
        /// workload starts in `/app`.
        fn asks(&self, uid: &str) -> Answer {
            self.ask("a", uid, "/app", SPKI)
        }

        /// `while_held` runs a change for the start.
        fn holds(&self, name: &str, uid: &str, generation: &str) -> bool {
            self.while_held(name, uid, generation, || ()).is_some()
        }
    }

    /// The generation of the launch of a first question, and where its
    /// result goes.
    fn first(answer: Answer) -> (String, watch::Sender<Outcome>) {
        match answer {
            Answer::First { launch, outcome } => (launch.generation, outcome),
            other => panic!("{other:?}"),
        }
    }

    fn known(answer: Answer) -> Outcome {
        match answer {
            Answer::Known(outcome) => outcome.borrow().clone(),
            other => panic!("{other:?}"),
        }
    }

    fn refused(answer: Answer) -> &'static str {
        match answer {
            Answer::Refused(why) => why,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_start_is_taken_when_the_launch_of_its_boot_has_a_manifest() {
        let tickets = Tickets::default();
        let launch = launch("g2");
        let generation = launch.generation.clone();
        let start = tickets.put("a", "u1", launch, || true).unwrap();
        // The boot before the one of this start can ask still.
        assert!(matches!(tickets.asks("u1"), Answer::NoTicket));
        start.arm();

        let (took, outcome) = first(tickets.asks("u1"));
        assert_eq!(took, generation);
        assert!(!start.taken());
        assert!(tickets.holds("a", "u1", &generation));
        // The launch is under way: a question of the boot waits for it.
        assert_eq!(known(tickets.asks("u1")), None);
        let part = manifest(&generation, "sandbox");
        outcome.send_replace(Some(Ok(part.clone())));
        assert!(start.taken());
        // The first reply was lost: the same manifest again.
        assert_eq!(known(tickets.asks("u1")), Some(Ok(part.clone())));
        assert_eq!(known(tickets.asks("u1")), Some(Ok(part)));

        // No second start of the actor while this one is under way.
        let second = tickets.put("a", "u1", self::launch("g3"), || true);
        assert_eq!(second.err(), Some(NoStart::Busy));
        assert!(start.taken());
        drop(start);
        assert!(!tickets.holds("a", "u1", &generation));
        // The next start of the actor: its own launch.
        let later = tickets.put("a", "u1", self::launch("g3"), || true).unwrap();
        later.arm();
        let (took, _outcome) = first(tickets.asks("u1"));
        assert!(took.starts_with("g3-"), "{took}");
        assert!(!later.taken());
    }

    #[test]
    fn a_boot_has_one_directory_and_one_key() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u1", launch("g1"), || true).unwrap();
        start.arm();
        let (_, outcome) = first(tickets.asks("u1"));
        for (workdir, tls_spki) in [("/other", SPKI), ("/app", "another key")] {
            let answer = tickets.ask("a", "u1", workdir, tls_spki);
            assert_eq!(refused(answer), OTHER_QUESTION);
        }
        // The launch of the first question goes on.
        assert_eq!(known(tickets.asks("u1")), None);
        // A launch with no manifest is no taken start.
        outcome.send_replace(Some(Err(Reported::First)));
        assert!(!start.taken());
        assert_eq!(known(tickets.asks("u1")), Some(Err(Reported::First)));

        // The directory and the key go with their start.
        drop(start);
        let later = tickets.put("a", "u1", launch("g2"), || true).unwrap();
        later.arm();
        first(tickets.ask("a", "u1", "/app", "another key"));
    }

    #[test]
    fn the_end_of_a_start_leaves_the_ticket_of_a_later_actor_of_the_name() {
        let tickets = Tickets::default();
        let first_start = tickets.put("a", "u1", launch("g1"), || true).unwrap();
        tickets.forget("a");
        let later = tickets.put("a", "u2", launch("g2"), || true).unwrap();
        later.arm();
        // The first start arms and ends: the ticket of the later actor stays.
        first_start.arm();
        drop(first_start);
        assert!(!later.taken());
        let (took, _outcome) = first(tickets.asks("u2"));
        assert!(took.starts_with("g2-"), "{took}");
    }

    #[test]
    fn a_start_with_a_failed_container_gives_no_launch() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u1", launch("g1"), || true).unwrap();
        start.arm();
        assert_eq!(tickets.failed("a", "u1"), None);
        let report = |about, text: &str| tickets.report("a", "u1", about, text.to_string());
        assert_eq!(report(Some("g1"), "the child ended"), Reported::Known);
        let (generation, _outcome) = first(tickets.asks("u1"));
        assert_eq!(
            report(Some(&generation), "the child ended"),
            Reported::First
        );
        assert_eq!(report(Some(&generation), "a later text"), Reported::Known);
        assert_eq!(tickets.failed("a", "u1").unwrap(), "the child ended");
        assert_eq!(refused(tickets.asks("u1")), NO_CHILD);
        assert!(!tickets.holds("a", "u1", &generation));

        drop(start);
        let second = tickets.put("a", "u1", launch("g2"), || true).unwrap();
        second.arm();
        assert_eq!(tickets.failed("a", "u1"), None);
        // The agent of the boot of g1 says again that its child ended.
        assert_eq!(
            report(Some(&generation), "the child ended"),
            Reported::Known
        );
        assert_eq!(tickets.failed("a", "u1"), None);
        // A container that can start no child.
        assert_eq!(report(None, "not root"), Reported::First);
        assert_eq!(tickets.failed("a", "u1").unwrap(), "not root");
        assert_eq!(refused(tickets.asks("u1")), NO_CHILD);
    }

    #[test]
    fn a_token_of_another_actor_of_the_name_gets_nothing() {
        let tickets = Tickets::default();
        let launch = launch("g1");
        let generation = launch.generation.clone();
        let start = tickets.put("a", "u2", launch, || true).unwrap();
        start.arm();
        assert!(matches!(tickets.asks("u1"), Answer::OtherActor));
        assert!(!tickets.holds("a", "u1", &generation));
        assert!(tickets.holds("a", "u2", &generation));
        let report = |uid, text: &str| tickets.report("a", uid, None, text.to_string());
        assert_eq!(report("u1", "the child ended"), Reported::OtherActor);
        assert_eq!(tickets.failed("a", "u2"), None);
        assert_eq!(tickets.failed("a", "u1"), None);
        // The question of the other actor took nothing.
        first(tickets.asks("u2"));
        assert_eq!(report("u2", "no child"), Reported::First);
        assert_eq!(tickets.failed("a", "u1"), None);
    }

    #[test]
    fn a_launch_with_no_manifest_is_the_report_of_its_own_start_only() {
        let tickets = Tickets::default();
        let launch = launch("g1");
        let failed =
            |uid, launch: &Launch| tickets.launch_failed("a", uid, launch, "no room".to_string());
        let start = tickets.put("a", "u1", launch.clone(), || true).unwrap();
        start.arm();
        // Another launch has the generation or the route of this one.
        let (mut generation, mut route) = (launch.clone(), launch.clone());
        generation.route = "another-route".to_string();
        route.generation = "another-generation".to_string();
        for other in [&generation, &route] {
            assert_eq!(failed("u1", other), Reported::NoBoot);
        }
        assert_eq!(failed("u2", &launch), Reported::NoBoot);
        assert_eq!(tickets.failed("a", "u1"), None);
        assert_eq!(failed("u1", &launch), Reported::First);
        assert_eq!(failed("u1", &launch), Reported::Known);
        assert_eq!(tickets.failed("a", "u1").unwrap(), "no room");

        // The start ended, and a later one has no report.
        drop(start);
        let later = tickets.put("a", "u1", self::launch("g2"), || true).unwrap();
        assert_eq!(failed("u1", &launch), Reported::NoBoot);
        drop(later);
        assert_eq!(failed("u1", &launch), Reported::NoBoot);
        assert_eq!(tickets.failed("a", "u1"), None);
        // The driver forgot the name: no entry of it again.
        tickets.forget("a");
        assert_eq!(failed("u1", &launch), Reported::NoBoot);
        assert!(matches!(tickets.asks("u2"), Answer::NoTicket));
    }

    #[test]
    fn a_ticket_is_there_from_the_put_to_the_end_of_its_start() {
        let tickets = Tickets::default();
        assert!(matches!(tickets.asks("u1"), Answer::NoTicket));

        let start = tickets.put("a", "u1", launch("g2"), || true).unwrap();
        start.arm();
        first(tickets.asks("u1"));
        drop(start);
        assert!(matches!(tickets.asks("u1"), Answer::NoTicket));
    }

    #[test]
    fn a_report_stays_after_the_start_and_goes_with_the_actor() {
        let tickets = Tickets::default();
        drop(tickets.put("a", "u1", launch("g1"), || true).unwrap());
        let report =
            |name, uid, about, text: &str| tickets.report(name, uid, about, text.to_string());
        assert_eq!(
            report("a", "u1", Some("g1"), "the child ended"),
            Reported::First
        );
        assert_eq!(tickets.failed("a", "u1").unwrap(), "the child ended");
        // The driver started again and holds nothing for the actor.
        assert_eq!(report("b", "u7", None, "no child"), Reported::First);
        assert_eq!(tickets.failed("b", "u7").unwrap(), "no child");

        tickets.forget("a");
        assert_eq!(tickets.failed("a", "u1"), None);
    }
}
