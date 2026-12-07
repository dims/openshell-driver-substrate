// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver holds for the agents of each actor: the launch of a
//! start that is under way, and why a container has no child. All of it is
//! in memory. A start has an end, so a ticket needs no clock: the driver
//! puts it before the calls of the start, and it ends when they return or
//! the start is cancelled. An actor has one start at a time.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use wire::{Manifest, Role};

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

#[derive(Debug, PartialEq)]
pub enum Answer {
    /// The part of the container.
    Part(Manifest),
    /// The part of the container, which went out before in this start: the
    /// agent waits with it and asks again, the first reply did not come to
    /// the agent, or another one asked for it.
    Again(Manifest),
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

    /// The answer to the agent of `role`, which asks for its part.
    pub fn ask(&self, name: &str, uid: &str, role: Role) -> Answer {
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
            Role::Supervisor => (&mut ticket.supervisor, &ticket.launch.supervisor),
            Role::Sandbox => (&mut ticket.sandbox, &ticket.launch.sandbox),
        };
        if std::mem::replace(given, true) {
            return Answer::Again(manifest.clone());
        }
        Answer::Part(manifest.clone())
    }

    /// A container of the actor has no child: the one of generation `about`
    /// ended or did not start, or the container can start none. False for a
    /// token of another actor of the name.
    pub fn report(&self, name: &str, uid: &str, about: Option<&str>, text: String) -> bool {
        let mut actors = self.lock();
        let actor = actors.entry(name.to_string()).or_insert_with(|| Actor {
            uid: uid.to_string(),
            ticket: None,
            failed: None,
        });
        if actor.uid != uid {
            return false;
        }
        // An agent of the boot before this start says again, each 30 s,
        // what ended there.
        let earlier = actor
            .ticket
            .as_ref()
            .is_some_and(|ticket| about.is_some_and(|about| about != ticket.launch.generation));
        if !earlier {
            actor.failed.get_or_insert(text);
        }
        true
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
        }
    }

    pub(crate) fn launch(generation: &str) -> Launch {
        Launch {
            generation: generation.to_string(),
            supervisor: manifest(generation, "supervisor"),
            sandbox: manifest(generation, "sandbox"),
        }
    }

    fn part(generation: &str, program: &str) -> Answer {
        Answer::Part(manifest(generation, program))
    }

    fn again(generation: &str, program: &str) -> Answer {
        Answer::Again(manifest(generation, program))
    }

    #[test]
    fn a_start_is_taken_when_both_parts_of_its_launch_went_out() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u1", launch("g2")).unwrap();
        let ask = |role| tickets.ask("a", "u1", role);

        assert_eq!(ask(Role::Sandbox), part("g2", "sandbox"));
        assert!(!start.taken());
        assert_eq!(ask(Role::Supervisor), part("g2", "supervisor"));
        assert!(start.taken());
        // The first reply was lost.
        assert_eq!(ask(Role::Supervisor), again("g2", "supervisor"));
        assert_eq!(ask(Role::Sandbox), again("g2", "sandbox"));

        // No second start of the actor while this one is under way.
        assert!(tickets.put("a", "u1", launch("g3")).is_none());
        assert!(start.taken());
        drop(start);
        // The next start of the actor: its own parts.
        let later = tickets.put("a", "u1", launch("g3")).unwrap();
        assert_eq!(ask(Role::Supervisor), part("g3", "supervisor"));
        assert!(!later.taken());
        assert_eq!(ask(Role::Sandbox), part("g3", "sandbox"));
        assert!(later.taken());
    }

    #[test]
    fn the_end_of_a_start_leaves_the_ticket_of_a_later_actor_of_the_name() {
        let tickets = Tickets::default();
        let first = tickets.put("a", "u1", launch("g1")).unwrap();
        tickets.forget("a");
        let later = tickets.put("a", "u2", launch("g2")).unwrap();
        drop(first);
        assert!(!later.taken());
        assert_eq!(
            tickets.ask("a", "u2", Role::Supervisor),
            part("g2", "supervisor")
        );
    }

    #[test]
    fn a_start_with_a_failed_container_gives_no_part() {
        let tickets = Tickets::default();
        let first = tickets.put("a", "u1", launch("g1")).unwrap();
        assert_eq!(tickets.failed("a", "u1"), None);
        let report = |about, text: &str| tickets.report("a", "u1", about, text.to_string());
        let refused = Answer::Refused("a container of this start has no child");
        assert!(report(Some("g1"), "the child ended"));
        assert!(report(Some("g1"), "a later text"));
        assert_eq!(tickets.failed("a", "u1").unwrap(), "the child ended");
        assert_eq!(tickets.ask("a", "u1", Role::Supervisor), refused);

        drop(first);
        let _second = tickets.put("a", "u1", launch("g2")).unwrap();
        assert_eq!(tickets.failed("a", "u1"), None);
        // The agent of the boot of g1 says again that its child ended.
        assert!(report(Some("g1"), "the child ended"));
        assert_eq!(tickets.failed("a", "u1"), None);
        assert_eq!(
            tickets.ask("a", "u1", Role::Supervisor),
            part("g2", "supervisor")
        );
        // A container that can start no child.
        assert!(report(None, "not root"));
        assert_eq!(tickets.failed("a", "u1").unwrap(), "not root");
        assert_eq!(tickets.ask("a", "u1", Role::Supervisor), refused);
    }

    #[test]
    fn a_token_of_another_actor_of_the_name_gets_nothing() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u2", launch("g1")).unwrap();
        assert_eq!(tickets.ask("a", "u1", Role::Supervisor), Answer::OtherActor);
        assert!(!tickets.report("a", "u1", None, "the child ended".to_string()));
        assert_eq!(tickets.failed("a", "u2"), None);
        assert_eq!(tickets.failed("a", "u1"), None);
        assert!(tickets.report("a", "u2", None, "no child".to_string()));
        assert_eq!(tickets.failed("a", "u1"), None);
        drop(start);
        let _again = tickets.put("a", "u2", launch("g1")).unwrap();
        // A new start: the actor of the token gets its part.
        assert_eq!(
            tickets.ask("a", "u2", Role::Supervisor),
            part("g1", "supervisor")
        );
    }

    #[test]
    fn a_ticket_is_there_from_the_put_to_the_end_of_its_start() {
        let tickets = Tickets::default();
        let ask = || tickets.ask("a", "u1", Role::Supervisor);
        assert_eq!(ask(), Answer::NoTicket);

        let start = tickets.put("a", "u1", launch("g2")).unwrap();
        assert_eq!(ask(), part("g2", "supervisor"));
        drop(start);
        assert_eq!(ask(), Answer::NoTicket);
    }

    #[test]
    fn a_report_stays_after_the_start_and_goes_with_the_actor() {
        let tickets = Tickets::default();
        drop(tickets.put("a", "u1", launch("g1")).unwrap());
        assert!(tickets.report("a", "u1", Some("g1"), "the child ended".to_string()));
        assert_eq!(tickets.failed("a", "u1").unwrap(), "the child ended");
        // The driver started again and holds nothing for the actor.
        assert!(tickets.report("b", "u7", None, "no child".to_string()));
        assert_eq!(tickets.failed("b", "u7").unwrap(), "no child");

        tickets.forget("a");
        assert_eq!(tickets.failed("a", "u1"), None);
    }
}
