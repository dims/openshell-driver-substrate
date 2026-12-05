// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver holds for the agents of each actor: the launch of a
//! start that is under way, and why a container has no child. All of it is
//! in memory. A start has an end, so a ticket needs no clock: the driver
//! puts it before `ResumeActor`, and it ends when the driver's call returns
//! or is cancelled.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use wire::{Manifest, Reply, Role};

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
    supervisor: Part,
    sandbox: Part,
}

/// How far the agent of a container is with its part of the launch.
#[derive(Default)]
struct Part {
    /// The driver gave it out.
    given: bool,
    /// The agent said that it runs it.
    runs: bool,
}

/// A start under way. Its ticket ends at the drop.
#[must_use]
pub struct Start<'a> {
    tickets: &'a Tickets,
    name: String,
    generation: String,
}

impl Start<'_> {
    /// The agent of each container said that it runs its part of the
    /// launch. The sandbox gets its part after the supervisor runs its own.
    pub fn taken(&self) -> bool {
        let actors = self.tickets.lock();
        let ticket = actors.get(&self.name).and_then(|a| a.ticket.as_ref());
        ticket.is_some_and(|t| t.launch.generation == self.generation && t.sandbox.runs)
    }
}

impl Drop for Start<'_> {
    fn drop(&mut self) {
        if let Some(actor) = self.tickets.lock().get_mut(&self.name) {
            // A later start of the actor has its own ticket.
            actor
                .ticket
                .take_if(|ticket| ticket.launch.generation == self.generation);
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Answer {
    Reply(Reply),
    /// The part of the container, which went out before in this start: the
    /// first reply did not come to the agent, or another one asked for it.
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
    /// what this returns.
    pub fn put(&self, name: &str, uid: &str, launch: Launch) -> Start<'_> {
        let start = Start {
            tickets: self,
            name: name.to_string(),
            generation: launch.generation.clone(),
        };
        let actor = Actor {
            uid: uid.to_string(),
            ticket: Some(Ticket {
                launch,
                supervisor: Part::default(),
                sandbox: Part::default(),
            }),
            failed: None,
        };
        self.lock().insert(name.to_string(), actor);
        start
    }

    /// The actor is deleted.
    pub fn forget(&self, name: &str) {
        self.lock().remove(name);
    }

    /// The answer to the agent of `role`, which runs generation `have`.
    pub fn ask(&self, name: &str, uid: &str, role: Role, have: Option<&str>) -> Answer {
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
        let (part, manifest) = match role {
            Role::Supervisor => (&mut ticket.supervisor, &ticket.launch.supervisor),
            // The sandbox dials the supervisor at its start.
            Role::Sandbox if !ticket.supervisor.runs => return Answer::Reply(Reply::Wait),
            Role::Sandbox => (&mut ticket.sandbox, &ticket.launch.sandbox),
        };
        // Nothing proves that the caller runs it. The reply names the
        // generation, and an agent that runs another one does not take it.
        if have == Some(ticket.launch.generation.as_str()) {
            part.runs = true;
            return Answer::Reply(Reply::Keep(ticket.launch.generation.clone()));
        }
        if std::mem::replace(&mut part.given, true) {
            return Answer::Again(manifest.clone());
        }
        Answer::Reply(Reply::Run(manifest.clone()))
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
        // An agent says again, each 30 s, what ended before this start.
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
            stop_grace_secs: 10,
        }
    }

    pub(crate) fn launch(generation: &str) -> Launch {
        Launch {
            generation: generation.to_string(),
            supervisor: manifest(generation, "supervisor"),
            sandbox: manifest(generation, "sandbox"),
        }
    }

    fn run(generation: &str, program: &str) -> Answer {
        Answer::Reply(Reply::Run(manifest(generation, program)))
    }

    fn again(generation: &str, program: &str) -> Answer {
        Answer::Again(manifest(generation, program))
    }

    fn keep(generation: &str) -> Answer {
        Answer::Reply(Reply::Keep(generation.to_string()))
    }

    const WAIT: Answer = Answer::Reply(Reply::Wait);

    #[test]
    fn the_sandbox_gets_its_part_after_the_supervisor_runs_its_own() {
        let tickets = Tickets::default();
        let start = tickets.put("a", "u1", launch("g2"));
        let ask = |role, have| tickets.ask("a", "u1", role, have);

        assert_eq!(ask(Role::Sandbox, Some("g1")), WAIT);
        assert_eq!(ask(Role::Supervisor, Some("g1")), run("g2", "supervisor"));
        // The supervisor has its part and does not listen yet.
        assert_eq!(ask(Role::Sandbox, None), WAIT);
        // The first reply was lost.
        assert_eq!(ask(Role::Supervisor, None), again("g2", "supervisor"));
        assert_eq!(ask(Role::Sandbox, None), WAIT);
        assert_eq!(ask(Role::Supervisor, Some("g2")), keep("g2"));
        assert_eq!(ask(Role::Sandbox, None), run("g2", "sandbox"));
        assert_eq!(ask(Role::Sandbox, Some("g1")), again("g2", "sandbox"));
        assert!(!start.taken());
        assert_eq!(ask(Role::Sandbox, Some("g2")), keep("g2"));
        assert!(start.taken());
        assert_eq!(ask(Role::Supervisor, Some("g2")), keep("g2"));

        // A later start of the actor: the agents take its launch only.
        let later = tickets.put("a", "u1", launch("g3"));
        for role in [Role::Supervisor, Role::Sandbox] {
            ask(role, Some("g2"));
            assert_eq!(ask(role, Some("g3")), keep("g3"));
        }
        assert!(later.taken());
        assert!(!start.taken());
    }

    #[test]
    fn a_start_with_a_failed_container_gives_no_part() {
        let tickets = Tickets::default();
        let first = tickets.put("a", "u1", launch("g1"));
        assert_eq!(tickets.failed("a", "u1"), None);
        let report = |about, text: &str| tickets.report("a", "u1", about, text.to_string());
        let refused = Answer::Refused("a container of this start has no child");
        assert!(report(Some("g1"), "the child ended"));
        assert!(report(Some("g1"), "a later text"));
        assert_eq!(tickets.failed("a", "u1").unwrap(), "the child ended");
        assert_eq!(tickets.ask("a", "u1", Role::Supervisor, None), refused);

        let _second = tickets.put("a", "u1", launch("g2"));
        assert_eq!(tickets.failed("a", "u1"), None);
        // The end of the first start does not end the second one.
        drop(first);
        // The agent has no child yet and says again that the one of g1 ended.
        assert!(report(Some("g1"), "the child ended"));
        assert_eq!(tickets.failed("a", "u1"), None);
        assert_eq!(
            tickets.ask("a", "u1", Role::Supervisor, None),
            run("g2", "supervisor")
        );
        // A container that can start no child.
        assert!(report(None, "not root"));
        assert_eq!(tickets.failed("a", "u1").unwrap(), "not root");
        assert_eq!(tickets.ask("a", "u1", Role::Supervisor, None), refused);
    }

    #[test]
    fn a_token_of_another_actor_of_the_name_gets_nothing() {
        let tickets = Tickets::default();
        let _start = tickets.put("a", "u2", launch("g1"));
        assert_eq!(
            tickets.ask("a", "u1", Role::Supervisor, None),
            Answer::OtherActor
        );
        assert!(!tickets.report("a", "u1", None, "the child ended".to_string()));
        assert_eq!(tickets.failed("a", "u2"), None);
        assert_eq!(tickets.failed("a", "u1"), None);
        assert!(tickets.report("a", "u2", None, "no child".to_string()));
        assert_eq!(tickets.failed("a", "u1"), None);
        let _again = tickets.put("a", "u2", launch("g1"));
        // A new start: the actor of the token gets its part.
        assert_eq!(
            tickets.ask("a", "u2", Role::Supervisor, None),
            run("g1", "supervisor")
        );
    }

    #[test]
    fn a_ticket_is_there_from_the_put_to_the_end_of_its_start() {
        let tickets = Tickets::default();
        let ask = || tickets.ask("a", "u1", Role::Supervisor, None);
        assert_eq!(ask(), Answer::NoTicket);

        let start = tickets.put("a", "u1", launch("g2"));
        assert_eq!(ask(), run("g2", "supervisor"));
        drop(start);
        assert_eq!(ask(), Answer::NoTicket);
    }

    #[test]
    fn a_report_stays_after_the_start_and_goes_with_the_actor() {
        let tickets = Tickets::default();
        drop(tickets.put("a", "u1", launch("g1")));
        assert!(tickets.report("a", "u1", Some("g1"), "the child ended".to_string()));
        assert_eq!(tickets.failed("a", "u1").unwrap(), "the child ended");
        // The driver started again and holds nothing for the actor.
        assert!(tickets.report("b", "u7", None, "no child".to_string()));
        assert_eq!(tickets.failed("b", "u7").unwrap(), "no child");

        tickets.forget("a");
        assert_eq!(tickets.failed("a", "u1"), None);
    }
}
