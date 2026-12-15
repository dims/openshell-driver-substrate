// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver holds for the agent of each actor: the launch of a start
//! that is under way, and why a container of that start has no child. All
//! of it is in memory, and the registry has that cause before the ticket.
//! A start has an end, so a ticket needs no clock: the driver puts it
//! before the calls of the start, and it ends when they return or the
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
    /// Why a container of the last start of the actor has no child. It
    /// goes at the next start.
    failed: Option<String>,
}

impl Actor {
    /// `text` is the cause of the start of the ticket, when that start has
    /// none. `keep` writes it for the sandbox first, and the ticket has
    /// the cause only after that write.
    fn fail(&mut self, text: String, keep: impl FnOnce(Cause<'_>, String) -> Reported) -> Reported {
        if self.failed.is_some() {
            return Reported::Known;
        }
        let Some(ticket) = &self.ticket else {
            return Reported::NoBoot;
        };
        let kept = keep(Cause::Attempt(&ticket.launch), text.clone());
        if kept == Reported::First {
            self.failed = Some(text);
        }
        kept
    }
}

/// What a cause that an agent reports is of, for the one that keeps it for
/// the sandbox.
#[derive(Clone, Copy, Debug)]
pub enum Cause<'a> {
    /// The start with this launch, which is under way.
    Attempt(&'a Launch),
    /// The boot of the launch with this generation. No start of the actor
    /// is under way.
    Boot(&'a str),
}

struct Ticket {
    launch: Launch,
    /// The boot of the start is the next one of the actor: the calls of
    /// the start that end the boot before it returned.
    armed: bool,
    boot: Option<Boot>,
}

impl Ticket {
    /// The launch of the boot has its manifest. `Launches::launch` gives it
    /// with the lock of the tickets, so a question or a cause comes before
    /// the manifest or after it.
    fn published(&self) -> bool {
        let boot = self.boot.as_ref();
        boot.is_some_and(|boot| matches!(*boot.outcome.borrow(), Some(Ok(_))))
    }
}

/// What the first question of a boot named, and the launch that it began.
struct Boot {
    workdir: String,
    tls_spki: String,
    outcome: watch::Receiver<Outcome>,
}

/// The manifest of a boot, or the reason that its launch gave none: each
/// question that reads the reason gives it to `Tickets::launch_failed`.
/// Nothing while the launch of the boot is under way.
pub type Outcome = Option<Result<Manifest, String>>;

/// A start under way. Its ticket ends at its `end` with no report of an
/// agent, and at the drop.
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

    /// The end of the start, after its resume answered, in one section of
    /// the lock of the tickets: a manifest or a report of an agent comes
    /// before that section and is the one of the start, or after it. A
    /// launch gets no manifest after it, and a report after it is the one
    /// of the boot that runs. `taken` runs in that section for a launch
    /// that has its manifest, with true for a start that worked.
    pub fn end(&self, taken: impl FnOnce(bool)) -> End {
        let mut actors = self.tickets.lock();
        let own = |ticket: &Ticket| ticket.launch.generation == self.generation;
        let actor = actors.get_mut(&self.name);
        let Some(actor) = actor.filter(|actor| actor.ticket.as_ref().is_some_and(own)) else {
            return End::NotTaken;
        };
        let ticket = actor.ticket.as_ref();
        let published = ticket.is_some_and(|ticket| ticket.armed && ticket.published());
        if published {
            taken(actor.failed.is_none());
        }
        if let Some(report) = &actor.failed {
            return End::Failed(report.clone());
        }
        actor.ticket = None;
        if published {
            End::Closed
        } else {
            End::NotTaken
        }
    }
}

/// How a start whose resume answered ends.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// An agent reported this: a container has no child. The ticket stays
    /// until the drop of the start.
    Failed(String),
    /// The launch of the start has no manifest, and its ticket is closed.
    NotTaken,
    /// The start worked, and its ticket is closed.
    Closed,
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

/// What the driver did with a report that a container has no child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reported {
    /// It is the first of its start or of its boot: the reason that the
    /// driver shows for the sandbox.
    First,
    /// The driver has a report of this start or of this boot.
    Known,
    /// The launch of the record is `stopping`, or the report names another
    /// generation than the ticket of a start that is not armed. The driver
    /// keeps nothing. The agent reports again: the boot runs still then,
    /// or it is over.
    Stopping,
    /// The report is of no start that is under way and of no boot that
    /// runs. The driver keeps nothing.
    NoBoot,
    /// The driver did not write the cause. It keeps nothing, and the agent
    /// says it again.
    Unkept,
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
    /// result of the launch of the first one, which is `launch`, comes
    /// here.
    Known {
        launch: Box<Launch>,
        outcome: watch::Receiver<Outcome>,
    },
    /// No start of the actor is under way, or the boot of the start did
    /// not begin yet.
    NoTicket,
    /// The token is of another actor of the name.
    OtherActor,
    /// The start has a report.
    Refused(&'static str),
    /// The first question of the boot named another directory or key. The
    /// launch is the one of the start: `Tickets::launch_failed` keeps the
    /// refusal for that start only.
    OtherQuestion(Box<Launch>),
    /// The driver did not keep the directory of the question, and why. The
    /// launch is the one of the start, as for `OtherQuestion`.
    NoWorkdir(Box<Launch>, String),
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
    ///
    /// `keep` keeps the directory for the sandbox, or says why not. It runs
    /// with the lock of the tickets, and only for a start whose boot
    /// began: a question of no start keeps nothing.
    pub fn ask(
        &self,
        name: &str,
        uid: &str,
        workdir: &str,
        tls_spki: &str,
        keep: impl FnOnce() -> Result<(), String>,
    ) -> Answer {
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
        if let Err(why) = keep() {
            return Answer::NoWorkdir(Box::new(ticket.launch.clone()), why);
        }
        match &ticket.boot {
            Some(boot) if boot.workdir == workdir && boot.tls_spki == tls_spki => Answer::Known {
                launch: Box::new(ticket.launch.clone()),
                outcome: boot.outcome.clone(),
            },
            Some(_) => Answer::OtherQuestion(Box::new(ticket.launch.clone())),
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

    /// An agent of the actor says that its container has no child: the one
    /// of generation `about` ended or did not start, or the container can
    /// start none and names no generation.
    ///
    /// While a start of the actor is under way, only that start has the
    /// report: one that names the generation of its launch, or one with no
    /// generation before the first question of its boot. With no start
    /// under way, the boot of the generation that the report names has it
    /// (`Cause::Boot`). A driver that started again holds no start, and
    /// takes the report of such a boot.
    ///
    /// `keep` writes the cause for the sandbox and says what it did. It
    /// runs with the lock of the tickets: no start of the actor begins or
    /// ends during it.
    ///
    /// Until a start ended the boot before its own, a report of another
    /// generation can be of that boot: the driver keeps nothing, and the
    /// agent says it again.
    pub fn report(
        &self,
        name: &str,
        uid: &str,
        about: Option<&str>,
        text: String,
        keep: impl FnOnce(Cause<'_>, String) -> Reported,
    ) -> Reported {
        let mut actors = self.lock();
        if let Some(actor) = actors.get_mut(name) {
            if actor.uid != uid {
                return Reported::OtherActor;
            }
            if let Some(ticket) = &actor.ticket {
                let generation = &ticket.launch.generation;
                let of_start = match about {
                    Some(about) => about == generation,
                    None => ticket.armed && ticket.boot.is_none(),
                };
                if !of_start {
                    return match about {
                        // The start did not end the boot before its own.
                        Some(_) if !ticket.armed => Reported::Stopping,
                        _ => Reported::NoBoot,
                    };
                }
                return actor.fail(text, keep);
            }
        }
        let Some(about) = about else {
            return Reported::NoBoot;
        };
        keep(Cause::Boot(about), text)
    }

    /// The driver refused a question of the agent of the actor
    /// `(name, uid)` before it asked for the ticket, and `text` says why:
    /// the report of the start whose boot began, which `keep` writes for
    /// the sandbox. A question of no such start is no report, and so is
    /// one that comes after the manifest of the boot: it changes nothing.
    pub fn refused(
        &self,
        name: &str,
        uid: &str,
        text: String,
        keep: impl FnOnce(Cause<'_>, String) -> Reported,
    ) -> Reported {
        let mut actors = self.lock();
        let Some(actor) = actors.get_mut(name) else {
            return Reported::NoBoot;
        };
        if actor.uid != uid {
            return Reported::OtherActor;
        }
        let ticket = actor.ticket.as_ref();
        if !ticket.is_some_and(|ticket| ticket.armed && !ticket.published()) {
            return Reported::NoBoot;
        }
        actor.fail(text, keep)
    }

    /// The launch `launch` of a boot of the actor `(name, uid)` gave no
    /// manifest, or the driver refused a question for its ticket: the
    /// report of its start, while that start is under way, which `keep`
    /// writes for the sandbox. A launch that comes back after its start is
    /// no report of a later start of the actor, and makes no entry for a
    /// name that the driver forgot. A question that the driver refuses
    /// after the manifest of the boot is no report: it changes nothing.
    pub fn launch_failed(
        &self,
        name: &str,
        uid: &str,
        launch: &Launch,
        text: String,
        keep: impl FnOnce(Cause<'_>, String) -> Reported,
    ) -> Reported {
        let mut actors = self.lock();
        let own = |ticket: &Ticket| {
            ticket.launch.generation == launch.generation
                && ticket.launch.route == launch.route
                && !ticket.published()
        };
        let actor = actors
            .get_mut(name)
            .filter(|actor| actor.uid == uid && actor.ticket.as_ref().is_some_and(own));
        let Some(actor) = actor else {
            return Reported::NoBoot;
        };
        actor.fail(text, keep)
    }

    /// Why a container of the actor has no child, when the driver has a
    /// report of its last start.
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
    use crate::plan::tests::{launch_of, relay};

    pub(crate) fn manifest(generation: &str, program: &str) -> Manifest {
        Manifest {
            generation: generation.to_string(),
            files: Vec::new(),
            env: BTreeMap::new(),
            argv: vec![program.to_string()],
            relay: relay(),
        }
    }

    /// A launch of the sandbox `a` for the gateway's generation.
    pub(crate) fn launch(generation: &str) -> Launch {
        launch_of("a", generation)
    }

    const SPKI: &str = "the key of a TLS client";

    impl Start<'_> {
        /// The agent of the boot asked, and the launch of this start has
        /// its manifest.
        pub(crate) fn taken(&self) -> bool {
            let actors = self.tickets.lock();
            let ticket = actors.get(&self.name).and_then(|a| a.ticket.as_ref());
            ticket
                .filter(|ticket| ticket.launch.generation == self.generation)
                .is_some_and(Ticket::published)
        }
    }

    impl Tickets {
        /// The question of the agent of the actor `a` of uid `uid`. Its
        /// workload starts in `/app`.
        fn asks(&self, uid: &str) -> Answer {
            self.ask("a", uid, "/app", SPKI, || Ok(()))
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
            Answer::Known { outcome, .. } => outcome.borrow().clone(),
            other => panic!("{other:?}"),
        }
    }

    fn refused(answer: Answer) -> &'static str {
        match answer {
            Answer::Refused(why) => why,
            other => panic!("{other:?}"),
        }
    }

    /// The registry keeps the cause of a start, and knows no boot.
    fn kept(cause: Cause<'_>, _text: String) -> Reported {
        match cause {
            Cause::Attempt(_) => Reported::First,
            Cause::Boot(_) => Reported::NoBoot,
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
        let (took, outcome) = first(tickets.asks("u1"));
        for (workdir, tls_spki) in [("/other", SPKI), ("/app", "another key")] {
            let answer = tickets.ask("a", "u1", workdir, tls_spki, || Ok(()));
            // The refusal names the launch of its start.
            let of_start = matches!(&answer, Answer::OtherQuestion(of) if of.generation == took);
            assert!(of_start, "{answer:?}");
        }
        // The launch of the first question goes on.
        assert_eq!(known(tickets.asks("u1")), None);
        // A launch with no manifest is no taken start.
        let no_room = "the pool has no room".to_string();
        outcome.send_replace(Some(Err(no_room.clone())));
        assert!(!start.taken());
        assert_eq!(known(tickets.asks("u1")), Some(Err(no_room)));

        // The directory and the key go with their start.
        drop(start);
        let later = tickets.put("a", "u1", launch("g2"), || true).unwrap();
        later.arm();
        first(tickets.ask("a", "u1", "/app", "another key", || Ok(())));
    }

    #[test]
    fn the_end_of_a_start_gives_its_report_or_closes_its_ticket() {
        let tickets = Tickets::default();
        let taken = std::cell::RefCell::new(Vec::new());
        let end = |start: &Start<'_>| start.end(|worked| taken.borrow_mut().push(worked));
        let text = "the child ended".to_string();
        // A launch with no manifest: the ticket closes while the start is
        // there, and that launch gets no manifest.
        let start = tickets.put("a", "u1", launch("g1"), || true).unwrap();
        start.arm();
        let (generation, _outcome) = first(tickets.asks("u1"));
        assert_eq!(end(&start), End::NotTaken);
        assert!(!tickets.holds("a", "u1", &generation));
        assert!(matches!(tickets.asks("u1"), Answer::NoTicket));
        assert!(taken.borrow().is_empty());
        drop(start);

        // A report of the agent that has its manifest: the start has it,
        // and the ticket stays.
        let start = tickets.put("a", "u1", launch("g2"), || true).unwrap();
        start.arm();
        let (generation, outcome) = first(tickets.asks("u1"));
        outcome.send_replace(Some(Ok(manifest(&generation, "/bin/app"))));
        let about = Some(generation.as_str());
        let reported = tickets.report("a", "u1", about, text.clone(), self::kept);
        assert_eq!(reported, Reported::First);
        assert_eq!(end(&start), End::Failed(text.clone()));
        assert_eq!(refused(tickets.asks("u1")), NO_CHILD);
        assert_eq!(*taken.borrow(), [false]);
        drop(start);

        // No report: the ticket closes, and a report after it is the one
        // of the boot that runs.
        let start = tickets.put("a", "u1", launch("g3"), || true).unwrap();
        start.arm();
        let (generation, outcome) = first(tickets.asks("u1"));
        outcome.send_replace(Some(Ok(manifest(&generation, "/bin/app"))));
        assert_eq!(end(&start), End::Closed);
        assert_eq!(*taken.borrow(), [false, true]);
        assert!(matches!(tickets.asks("u1"), Answer::NoTicket));
        let of_boot = |cause: Cause<'_>, _text: String| match cause {
            Cause::Boot(of) if of == generation => Reported::First,
            other => panic!("{other:?}"),
        };
        let about = Some(generation.as_str());
        let reported = tickets.report("a", "u1", about, text, of_boot);
        assert_eq!(reported, Reported::First);
        assert_eq!(tickets.failed("a", "u1"), None);
        assert_eq!(end(&start), End::NotTaken);
        assert_eq!(*taken.borrow(), [false, true]);
    }

    #[test]
    fn a_question_keeps_its_directory_for_a_start_whose_boot_began_only() {
        let tickets = Tickets::default();
        let kept = std::cell::Cell::new(0);
        let ask = |uid, keep: Result<(), String>| {
            tickets.ask("a", uid, "/app", SPKI, || {
                kept.set(kept.get() + 1);
                keep
            })
        };
        assert!(matches!(ask("u1", Ok(())), Answer::NoTicket));
        let launch = launch("g1");
        let generation = launch.generation.clone();
        let start = tickets.put("a", "u1", launch, || true).unwrap();
        assert!(matches!(ask("u1", Ok(())), Answer::NoTicket));
        start.arm();
        assert!(matches!(ask("u2", Ok(())), Answer::OtherActor));
        assert_eq!(kept.get(), 0);

        // A directory that the driver did not keep takes no launch. The
        // refusal names the launch of its start.
        let answer = ask("u1", Err("another directory".to_string()));
        let Answer::NoWorkdir(of, why) = answer else {
            panic!("{answer:?}");
        };
        assert_eq!(
            (of.generation, why.as_str()),
            (generation, "another directory")
        );
        first(ask("u1", Ok(())));
        assert_eq!(kept.get(), 2);
        // A start with a report keeps no directory.
        assert_eq!(
            tickets.refused("a", "u1", "no key".to_string(), self::kept),
            Reported::First
        );
        assert_eq!(refused(ask("u1", Ok(()))), NO_CHILD);
        assert_eq!(kept.get(), 2);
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
        let report = |about, text: &str| tickets.report("a", "u1", about, text.to_string(), kept);
        // The generation of the gateway is not the one of the launch.
        assert_eq!(report(Some("g1"), "the child ended"), Reported::NoBoot);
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
            Reported::NoBoot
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
        let report =
            |uid, about, text: &str| tickets.report("a", uid, about, text.to_string(), kept);
        assert_eq!(report("u1", None, "the child ended"), Reported::OtherActor);
        assert_eq!(tickets.failed("a", "u2"), None);
        assert_eq!(tickets.failed("a", "u1"), None);
        // The question of the other actor took nothing.
        first(tickets.asks("u2"));
        assert_eq!(report("u2", Some(&generation), "no child"), Reported::First);
        assert_eq!(tickets.failed("a", "u1"), None);
    }

    #[test]
    fn a_launch_with_no_manifest_is_the_report_of_its_own_start_only() {
        let tickets = Tickets::default();
        let launch = launch("g1");
        let failed = |uid, launch: &Launch| {
            tickets.launch_failed("a", uid, launch, "no room".to_string(), kept)
        };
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
    fn a_report_with_a_start_under_way_is_of_that_start_or_of_nothing() {
        let tickets = Tickets::default();
        let report =
            |about: Option<&str>| tickets.report("a", "u1", about, "no child".to_string(), kept);
        let start = tickets.put("a", "u1", launch("g1"), || true).unwrap();
        // The start did not end the boot before it yet: the agent of that
        // boot says its report again.
        assert_eq!(report(None), Reported::NoBoot);
        assert_eq!(report(Some("g0")), Reported::Stopping);
        assert_eq!(tickets.failed("a", "u1"), None);
        start.arm();
        assert_eq!(report(Some("g0")), Reported::NoBoot);
        // After the first question of the boot, a report names the
        // generation of its launch.
        let (generation, _outcome) = first(tickets.asks("u1"));
        assert_eq!(report(None), Reported::NoBoot);
        assert_eq!(tickets.failed("a", "u1"), None);
        assert_eq!(report(Some(&generation)), Reported::First);
        assert_eq!(report(Some(&generation)), Reported::Known);
        assert_eq!(tickets.failed("a", "u1").unwrap(), "no child");
    }

    #[test]
    fn a_report_with_no_start_under_way_is_of_the_boot_that_it_names() {
        // A driver that started again has no entry of the actor.
        let tickets = Tickets::default();
        let report = |about, says| {
            let keep = |cause: Cause<'_>, text: String| {
                assert!(matches!(cause, Cause::Boot("g1")), "{cause:?}");
                assert_eq!(text, "no child");
                says
            };
            tickets.report("a", "u1", about, "no child".to_string(), keep)
        };
        use Reported::{First, Known, NoBoot, Stopping, Unkept};
        for says in [First, Known, Stopping, Unkept, NoBoot] {
            assert_eq!(report(Some("g1"), says), says);
        }
        // A report with no generation is of no boot: nothing keeps it.
        let none = |_: Cause<'_>, _: String| panic!("a report of no boot");
        let got = tickets.report("a", "u1", None, "no child".to_string(), none);
        assert_eq!(got, NoBoot);
        // The cause of a boot is in the registry only: no entry here.
        assert_eq!(tickets.failed("a", "u1"), None);
        assert!(matches!(tickets.asks("u9"), Answer::NoTicket));
    }

    #[test]
    fn a_ticket_has_the_cause_of_its_start_after_the_registry_only() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u1", launch("g1"), || true).unwrap();
        start.arm();
        let (generation, _outcome) = first(tickets.asks("u1"));
        let report = |keep: fn(Cause<'_>, String) -> Reported| {
            tickets.report("a", "u1", Some(&generation), "no child".to_string(), keep)
        };
        // The registry did not write the cause: the start is as it was,
        // and the agent says its report again.
        assert_eq!(report(|_, _| Reported::Unkept), Reported::Unkept);
        assert_eq!(tickets.failed("a", "u1"), None);
        assert!(tickets.holds("a", "u1", &generation));
        assert_eq!(known(tickets.asks("u1")), None);
        assert_eq!(report(kept), Reported::First);
        assert_eq!(tickets.failed("a", "u1").unwrap(), "no child");
        // The registry has the cause: the ticket asks it no more.
        assert_eq!(report(|_, _| panic!("a known cause")), Reported::Known);

        // The start ended: its report is of a boot, and the registry
        // answers it. The cause of the ticket goes with the actor.
        drop(start);
        assert_eq!(report(kept), Reported::NoBoot);
        assert_eq!(tickets.failed("a", "u1").unwrap(), "no child");
        tickets.forget("a");
        assert_eq!(tickets.failed("a", "u1"), None);
    }

    #[test]
    fn a_report_for_a_name_that_the_driver_forgot_keeps_nothing() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u1", launch("g1"), || true).unwrap();
        start.arm();
        let (generation, _outcome) = first(tickets.asks("u1"));
        // The delete of the sandbox retires the launch and forgets the name.
        tickets.forget("a");
        drop(start);
        for about in [Some(generation.as_str()), None] {
            let got = tickets.report("a", "u1", about, "late".to_string(), kept);
            assert_eq!(got, Reported::NoBoot);
        }
        assert_eq!(
            tickets.refused("a", "u1", "late".to_string(), kept),
            Reported::NoBoot
        );
        assert_eq!(tickets.failed("a", "u1"), None);
        // The tickets have no entry of the name: a later actor of it is no
        // other actor.
        assert!(matches!(tickets.asks("u2"), Answer::NoTicket));
    }

    #[test]
    fn a_refused_question_is_the_report_of_a_start_whose_boot_began_only() {
        let tickets = Tickets::default();
        let refused = |uid| tickets.refused("a", uid, "no key".to_string(), kept);
        assert_eq!(refused("u1"), Reported::NoBoot);
        assert!(matches!(tickets.asks("u2"), Answer::NoTicket));
        let start = tickets.put("a", "u1", launch("g1"), || true).unwrap();
        assert_eq!(refused("u1"), Reported::NoBoot);
        start.arm();
        assert_eq!(refused("u2"), Reported::OtherActor);
        assert_eq!(tickets.failed("a", "u1"), None);
        // Also after the first question of the boot.
        first(tickets.asks("u1"));
        assert_eq!(refused("u1"), Reported::First);
        assert_eq!(refused("u1"), Reported::Known);
        assert_eq!(tickets.failed("a", "u1").unwrap(), "no key");
        drop(start);
        assert_eq!(refused("u1"), Reported::NoBoot);
    }
}
