// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver holds for the agents of each actor: the launch of a
//! start that is under way, and why a container has no child. All of it is
//! in memory. A start has an end, so a ticket needs no clock: the driver
//! puts it before the calls of the start, and it ends when they return or
//! the start is cancelled. An actor has one start at a time.
//!
//! The supervisor's part names the directory that the workload starts in.
//! Only the sandbox container has it, so its agent says it with its
//! question, and the supervisor's agent gets no part before that.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;
use tokio::sync::futures::Notified;
use wire::{Manifest, Role};

use crate::plan::Launch;

#[derive(Default)]
pub struct Tickets {
    /// By actor name.
    actors: Mutex<HashMap<String, Actor>>,
    /// An agent said something that changes the answer to `Answer::Wait`.
    changed: Notify,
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
    /// Where the workload starts, from the agent of the sandbox container.
    workdir: Option<String>,
    /// The driver handed the part of this container out.
    supervisor: bool,
    sandbox: bool,
}

/// A start under way. Its ticket ends at the drop.
#[must_use]
pub struct Start<'a> {
    tickets: &'a Tickets,
    name: String,
    generation: String,
}

impl Start<'_> {
    /// The driver handed out both parts of the launch. An agent runs the
    /// part that it got last.
    pub fn taken(&self) -> bool {
        let actors = self.tickets.lock();
        let ticket = actors.get(&self.name).and_then(|a| a.ticket.as_ref());
        ticket.is_some_and(|t| t.launch.generation == self.generation && t.supervisor && t.sandbox)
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

/// What the driver did with a report of an agent.
#[derive(Debug, PartialEq, Eq)]
pub enum Reported {
    /// It is the first since the last start: the reason that the driver
    /// shows for the sandbox.
    First,
    /// The driver has a report of this start, or the report is of the boot
    /// before it.
    Known,
    /// The token is of another actor of the name.
    OtherActor,
}

#[derive(Debug, PartialEq)]
pub enum Answer {
    /// The part of the container.
    Part(Manifest),
    /// The part of the container, which went out before in this start: the
    /// agent waits with it and asks again, the first reply did not come to
    /// the agent, or another one asked for it.
    Again(Manifest),
    /// The agent of the sandbox container did not say yet where the
    /// workload starts, and the supervisor's part names it.
    Wait,
    /// No start of the actor is under way.
    NoTicket,
    /// The token is of another actor of the name.
    OtherActor,
    Refused(&'static str),
}

impl Tickets {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Actor>> {
        self.actors.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A start of the actor is under way with `launch`, until the drop of
    /// what this returns. None while another start of the actor is under
    /// way: its agents would get the parts of two launches.
    pub fn put(&self, name: &str, uid: &str, launch: Launch) -> Option<Start<'_>> {
        let mut actors = self.lock();
        if actors.get(name).is_some_and(|actor| actor.ticket.is_some()) {
            return None;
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
                workdir: None,
                supervisor: false,
                sandbox: false,
            }),
            failed: None,
        };
        actors.insert(name.to_string(), actor);
        Some(start)
    }

    /// The actor is deleted.
    pub fn forget(&self, name: &str) {
        self.lock().remove(name);
    }

    /// Ends when an agent says something that changes the answer to
    /// `Answer::Wait`, from the call on.
    pub fn changed(&self) -> Notified<'_> {
        self.changed.notified()
    }

    /// The answer to the agent of `role`, which asks for its part. The one
    /// of the sandbox container says that the workload starts in `workdir`.
    pub fn ask(&self, name: &str, uid: &str, role: Role, workdir: Option<&str>) -> Answer {
        let mut actors = self.lock();
        let Some(actor) = actors.get_mut(name) else {
            return Answer::NoTicket;
        };
        if actor.uid != uid {
            return Answer::OtherActor;
        }
        let Some(ticket) = &mut actor.ticket else {
            return Answer::NoTicket;
        };
        // One start is one try: its tokens are in a process that ended.
        if actor.failed.is_some() {
            return Answer::Refused("a container of this start has no child");
        }
        let (given, manifest) = match role {
            Role::Supervisor => match &ticket.workdir {
                Some(workdir) => (
                    &mut ticket.supervisor,
                    ticket.launch.supervisor_part(workdir),
                ),
                None => return Answer::Wait,
            },
            Role::Sandbox => {
                if let Some(workdir) = workdir {
                    // A boot has one such directory.
                    ticket.workdir.get_or_insert_with(|| workdir.to_string());
                    self.changed.notify_waiters();
                }
                (&mut ticket.sandbox, ticket.launch.sandbox.clone())
            }
        };
        if std::mem::replace(given, true) {
            return Answer::Again(manifest);
        }
        Answer::Part(manifest)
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
        self.changed.notify_waiters();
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

    pub(crate) fn launch(generation: &str) -> Launch {
        Launch {
            generation: generation.to_string(),
            supervisor: manifest(generation, "supervisor"),
            sandbox: manifest(generation, "sandbox"),
        }
    }

    /// The part of a container of `launch(generation)`. The supervisor's
    /// names the directory `/app`.
    fn part_of(generation: &str, role: Role) -> Manifest {
        match role {
            Role::Supervisor => launch(generation).supervisor_part("/app"),
            Role::Sandbox => manifest(generation, "sandbox"),
        }
    }

    fn part(generation: &str, role: Role) -> Answer {
        Answer::Part(part_of(generation, role))
    }

    fn again(generation: &str, role: Role) -> Answer {
        Answer::Again(part_of(generation, role))
    }

    const SUPERVISOR: Role = Role::Supervisor;
    const SANDBOX: Role = Role::Sandbox;

    impl Tickets {
        /// The question of the agent of `role` in the actor `a` of uid
        /// `uid`. The workload of the sandbox container starts in `/app`.
        fn asks(&self, uid: &str, role: Role) -> Answer {
            let workdir = (role == SANDBOX).then_some("/app");
            self.ask("a", uid, role, workdir)
        }
    }

    #[test]
    fn a_start_is_taken_when_both_parts_of_its_launch_went_out() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u1", launch("g2")).unwrap();
        let ask = |role| tickets.asks("u1", role);

        assert_eq!(ask(SANDBOX), part("g2", SANDBOX));
        assert!(!start.taken());
        assert_eq!(ask(SUPERVISOR), part("g2", SUPERVISOR));
        assert!(start.taken());
        // The first reply was lost.
        assert_eq!(ask(SUPERVISOR), again("g2", SUPERVISOR));
        assert_eq!(ask(SANDBOX), again("g2", SANDBOX));

        // No second start of the actor while this one is under way.
        assert!(tickets.put("a", "u1", launch("g3")).is_none());
        assert!(start.taken());
        drop(start);
        // The next start of the actor: its own parts.
        let later = tickets.put("a", "u1", launch("g3")).unwrap();
        assert_eq!(ask(SANDBOX), part("g3", SANDBOX));
        assert!(!later.taken());
        assert_eq!(ask(SUPERVISOR), part("g3", SUPERVISOR));
        assert!(later.taken());
    }

    #[tokio::test]
    async fn the_part_of_the_supervisor_waits_for_the_directory_of_the_sandbox_container() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u1", launch("g1")).unwrap();
        let changed = tickets.changed();
        assert_eq!(tickets.asks("u1", SUPERVISOR), Answer::Wait);
        assert!(!start.taken());

        assert_eq!(tickets.asks("u1", SANDBOX), part("g1", SANDBOX));
        // The one that waits asks again now.
        changed.await;
        assert_eq!(tickets.asks("u1", SUPERVISOR), part("g1", SUPERVISOR));
        assert!(start.taken());
        // A boot has one directory: a later one changes nothing.
        let other = tickets.ask("a", "u1", SANDBOX, Some("/other"));
        assert_eq!(other, again("g1", SANDBOX));
        assert_eq!(tickets.asks("u1", SUPERVISOR), again("g1", SUPERVISOR));

        // The directory goes with its start.
        drop(start);
        let _later = tickets.put("a", "u1", launch("g2")).unwrap();
        assert_eq!(tickets.asks("u1", SUPERVISOR), Answer::Wait);
        // A report ends the wait too.
        let changed = tickets.changed();
        let reported = tickets.report("a", "u1", None, "not root".to_string());
        assert_eq!(reported, Reported::First);
        changed.await;
        assert_eq!(
            tickets.asks("u1", SUPERVISOR),
            Answer::Refused("a container of this start has no child")
        );
    }

    #[test]
    fn the_end_of_a_start_leaves_the_ticket_of_a_later_actor_of_the_name() {
        let tickets = Tickets::default();
        let first = tickets.put("a", "u1", launch("g1")).unwrap();
        tickets.forget("a");
        let later = tickets.put("a", "u2", launch("g2")).unwrap();
        drop(first);
        assert!(!later.taken());
        assert_eq!(tickets.asks("u2", SANDBOX), part("g2", SANDBOX));
    }

    #[test]
    fn a_start_with_a_failed_container_gives_no_part() {
        let tickets = Tickets::default();
        let first = tickets.put("a", "u1", launch("g1")).unwrap();
        assert_eq!(tickets.failed("a", "u1"), None);
        let report = |about, text: &str| tickets.report("a", "u1", about, text.to_string());
        let refused = Answer::Refused("a container of this start has no child");
        assert_eq!(report(Some("g1"), "the child ended"), Reported::First);
        assert_eq!(report(Some("g1"), "a later text"), Reported::Known);
        assert_eq!(tickets.failed("a", "u1").unwrap(), "the child ended");
        assert_eq!(tickets.asks("u1", SANDBOX), refused);

        drop(first);
        let _second = tickets.put("a", "u1", launch("g2")).unwrap();
        assert_eq!(tickets.failed("a", "u1"), None);
        // The agent of the boot of g1 says again that its child ended.
        assert_eq!(report(Some("g1"), "the child ended"), Reported::Known);
        assert_eq!(tickets.failed("a", "u1"), None);
        assert_eq!(tickets.asks("u1", SANDBOX), part("g2", SANDBOX));
        // A container that can start no child.
        assert_eq!(report(None, "not root"), Reported::First);
        assert_eq!(tickets.failed("a", "u1").unwrap(), "not root");
        assert_eq!(tickets.asks("u1", SANDBOX), refused);
    }

    #[test]
    fn a_token_of_another_actor_of_the_name_gets_nothing() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u2", launch("g1")).unwrap();
        assert_eq!(tickets.asks("u1", SANDBOX), Answer::OtherActor);
        // Its directory is not the one of this actor.
        assert_eq!(tickets.asks("u2", SUPERVISOR), Answer::Wait);
        let report = |uid, text: &str| tickets.report("a", uid, None, text.to_string());
        assert_eq!(report("u1", "the child ended"), Reported::OtherActor);
        assert_eq!(tickets.failed("a", "u2"), None);
        assert_eq!(tickets.failed("a", "u1"), None);
        assert_eq!(report("u2", "no child"), Reported::First);
        assert_eq!(tickets.failed("a", "u1"), None);
        drop(start);
        let _again = tickets.put("a", "u2", launch("g1")).unwrap();
        // A new start: the actor of the token gets its part.
        assert_eq!(tickets.asks("u2", SANDBOX), part("g1", SANDBOX));
    }

    #[test]
    fn a_ticket_is_there_from_the_put_to_the_end_of_its_start() {
        let tickets = Tickets::default();
        let ask = || tickets.asks("u1", SANDBOX);
        assert_eq!(ask(), Answer::NoTicket);

        let start = tickets.put("a", "u1", launch("g2")).unwrap();
        assert_eq!(ask(), part("g2", SANDBOX));
        drop(start);
        assert_eq!(ask(), Answer::NoTicket);
    }

    #[test]
    fn a_report_stays_after_the_start_and_goes_with_the_actor() {
        let tickets = Tickets::default();
        drop(tickets.put("a", "u1", launch("g1")).unwrap());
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
