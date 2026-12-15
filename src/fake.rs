// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! An in-memory `ateapi.Control` for tests. It keeps the rules of ate-api-server
//! that the driver's sequences depend on. Each rule names its source in
//! Substrate at the commit in `substrate.rev`, under
//! `cmd/ateapi/internal/controlapi`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::oneshot;
use tonic::Status;

use crate::ateapi::{self, ActorState};
use crate::substrate::{ActorReader, ActorWriter};

#[derive(Default)]
struct State {
    atespaces: BTreeSet<String>,
    templates: BTreeSet<String>,
    actors: BTreeMap<String, ateapi::Actor>,
    /// Actor name to its egress policy.
    policies: BTreeMap<String, ateapi::EgressPolicy>,
    uids: u64,
    /// RPC to the answers a test set for its next calls, oldest first.
    failures: HashMap<&'static str, VecDeque<Status>>,
    /// RPC to what a test does right before its next call.
    hooks: HashMap<&'static str, Hook>,
    pages: VecDeque<ateapi::ListActorsResponse>,
    /// RPC to what its next call waits for.
    holds: HashMap<&'static str, oneshot::Receiver<()>>,
    resume_hangs: bool,
    resume_answer_lost: Option<Status>,
    create_answer_lost: Option<Status>,
    delete_answer_lost: Option<Status>,
    /// What the agent of an actor does at a wakeup, by its name and uid.
    agents: Option<Agents>,
    calls: Vec<String>,
}

type Hook = Box<dyn FnOnce(&FakeControl) + Send>;
type Agents = Arc<dyn Fn(String, String) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Default)]
pub struct FakeControl(Mutex<State>);

fn state_of(actor: &ateapi::Actor) -> ActorState {
    actor
        .status
        .as_ref()
        .map_or(ActorState::Unspecified, |s| s.state())
}

/// Why every CRASHED actor of the fake crashed.
pub const CRASH_MESSAGE: &str = "the worker pod is gone";

/// Each write of an actor adds 1 to its version (`../store/atepg/atepg.go:448`).
/// `crash` is set with CRASHED and cleared with any other state
/// (`api/ateapi/v1/ateapi.proto:1056-1057`). An actor that begins to run
/// has a new activation (`workflow_resume.go:801`, `948`). It has none
/// before it runs (`api/ateapi/v1/ateapi.proto:1350-1353`), and its worker
/// goes with a suspend, a revert and a crash (`workflow_suspend.go:415`,
/// `workflow_revert.go:268`, `crash.go:151`).
fn set_state(actor: &mut ateapi::Actor, state: ActorState) {
    let before = state_of(actor);
    let status = actor.status.get_or_insert_default();
    status.state = state as i32;
    status.crash = (state == ActorState::Crashed).then(|| ateapi::ActorCrash {
        message: CRASH_MESSAGE.to_string(),
        ..Default::default()
    });
    let metadata = actor.metadata.get_or_insert_default();
    metadata.version += 1;
    match state {
        ActorState::Running if before != ActorState::Running => {
            status.worker_assignment = Some(ateapi::WorkerAssignment {
                actor_activation_uid: format!("{}-activation-{}", metadata.uid, metadata.version),
                ..Default::default()
            });
        }
        ActorState::Resuming | ActorState::Suspended | ActorState::Crashed => {
            status.worker_assignment = None;
        }
        _ => {}
    }
}

/// The activation of the boot of `actor`: empty for an actor with no boot.
pub fn activation_of(actor: &ateapi::Actor) -> &str {
    let worker = actor
        .status
        .as_ref()
        .and_then(|s| s.worker_assignment.as_ref());
    worker.map_or("", |worker| worker.actor_activation_uid.as_str())
}

/// `ABORTED` for a guard the actor does not match. An empty uid and a zero
/// version check nothing. `preconditions.go:43-52`, `../store/store.go:442-450`.
fn check_guards(actor: &ateapi::Actor, uid: &str, version: i64) -> Result<(), Status> {
    let metadata = actor.metadata.clone().unwrap_or_default();
    let name = &metadata.name;
    if !uid.is_empty() && uid != metadata.uid {
        return Err(Status::aborted(format!(
            "Actor {name} does not have uid {uid}"
        )));
    }
    if version != 0 && version != metadata.version {
        return Err(Status::aborted(format!(
            "Actor {name} is not at version {version}, please retry"
        )));
    }
    Ok(())
}

fn name_of(object: Option<&ateapi::ObjectRef>) -> String {
    object.map(|o| o.name.clone()).unwrap_or_default()
}

fn no_actor(name: &str) -> Status {
    Status::not_found(format!("Actor {name} not found"))
}

impl FakeControl {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Record the call. The failure a test set for this RPC is its answer.
    fn call(&self, rpc: &'static str, subject: &str) -> Result<MutexGuard<'_, State>, Status> {
        // The hook takes the lock itself.
        let hook = self.state().hooks.remove(rpc);
        if let Some(hook) = hook {
            hook(self);
        }
        let mut state = self.state();
        state.calls.push(format!("{rpc} {subject}"));
        match state.failures.get_mut(rpc).and_then(VecDeque::pop_front) {
            Some(status) => Err(status),
            None => Ok(state),
        }
    }

    /// The calls since the last take, as `<RPC> <object name>`.
    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.state().calls)
    }

    /// The next call of `rpc` fails with `status` and changes nothing. A
    /// second `fail_next` is for the call after that one.
    pub fn fail_next(&self, rpc: &'static str, status: Status) {
        self.state()
            .failures
            .entry(rpc)
            .or_default()
            .push_back(status);
    }

    /// `change` runs right before the next call of `rpc`: what another writer
    /// does between a read and a write of the driver.
    pub fn before(&self, rpc: &'static str, change: impl FnOnce(&Self) + Send + 'static) {
        self.state().hooks.insert(rpc, Box::new(change));
    }

    /// The next `GetActor`, `CreateActor` or `SuspendActor`, as `rpc` says,
    /// waits until the test sends or drops what this returns. `GetActor`
    /// waits with its answer: the driver gets a read from before what the
    /// test does then. `CreateActor` and `SuspendActor` wait before they
    /// write.
    pub fn hold_next(&self, rpc: &'static str) -> oneshot::Sender<()> {
        let held = matches!(rpc, "GetActor" | "CreateActor" | "SuspendActor");
        assert!(held, "{rpc}");
        let (release, held) = oneshot::channel();
        self.state().holds.insert(rpc, held);
        release
    }

    async fn held(&self, rpc: &'static str) {
        let held = self.state().holds.remove(rpc);
        if let Some(held) = held {
            held.await.ok();
        }
    }

    /// An actor that something other than the driver made. It replaces an
    /// actor of the same name, as a delete and a create do.
    pub fn add_actor(&self, name: &str, template: &str, state: ActorState) {
        let mut fake = self.state();
        fake.uids += 1;
        let mut actor = ateapi::Actor {
            metadata: Some(ateapi::ResourceMetadata {
                name: name.to_string(),
                uid: format!("uid-{}", fake.uids),
                ..Default::default()
            }),
            actor_template: Some(ateapi::ObjectRef {
                name: template.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        set_state(&mut actor, state);
        fake.actors.insert(name.to_string(), actor);
    }

    /// The actor `name` is gone, with its policy: what Substrate does when
    /// it ends a delete whose answer did not come.
    pub fn remove_actor(&self, name: &str) {
        let mut fake = self.state();
        fake.policies.remove(name);
        fake.actors.remove(name);
    }

    /// `agents` runs at each wakeup of an actor, by its name and uid,
    /// before `ResumeActor` returns.
    pub fn at_wakeup<F, Fut>(&self, agents: F)
    where
        F: Fn(String, String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.state().agents = Some(Arc::new(move |name, uid| Box::pin(agents(name, uid))));
    }

    /// The next `ResumeActor` does not return: no wakeup probe gets its 200.
    pub fn hang_next_resume(&self) {
        self.state().resume_hangs = true;
    }

    /// The next `ResumeActor` does what it does, and its caller gets
    /// `status`: the answer did not come.
    pub fn lose_next_resume_answer(&self, status: Status) {
        self.state().resume_answer_lost = Some(status);
    }

    /// The next `CreateActor` does what it does, and its caller gets
    /// `status`: the answer did not come.
    pub fn lose_next_create_answer(&self, status: Status) {
        self.state().create_answer_lost = Some(status);
    }

    /// The next `DeleteActor` does what it does, and its caller gets
    /// `status`: the answer did not come.
    pub fn lose_next_delete_answer(&self, status: Status) {
        self.state().delete_answer_lost = Some(status);
    }

    /// The rules of the actor's egress policy.
    pub fn policy_rules(&self, actor: &str) -> Option<Vec<ateapi::EgressRule>> {
        self.state().policies.get(actor).map(|p| p.rules.clone())
    }

    /// Gives the actor's egress policy other rules.
    pub fn set_policy_rules(&self, actor: &str, rules: Vec<ateapi::EgressRule>) {
        self.state().policies.get_mut(actor).unwrap().rules = rules;
    }

    pub fn actor_state(&self, name: &str) -> Option<ActorState> {
        self.state().actors.get(name).map(state_of)
    }

    /// `activation_of` the actor.
    pub fn activation(&self, name: &str) -> String {
        activation_of(&self.state().actors[name]).to_string()
    }

    /// What Substrate does with an actor on its own: a crash, an operator's
    /// resume.
    pub fn set_actor_state(&self, name: &str, state: ActorState) {
        set_state(self.state().actors.get_mut(name).unwrap(), state);
    }

    /// The actor as `edit` makes it, with no rule of `set_state`: for a
    /// read that names no uid, no version or no activation.
    pub fn edit_actor(&self, name: &str, edit: impl FnOnce(&mut ateapi::Actor)) {
        edit(self.state().actors.get_mut(name).unwrap());
    }

    /// `ListActors` answers with these pages, in order, before it lists the
    /// actors it holds.
    pub fn set_pages(&self, pages: Vec<ateapi::ListActorsResponse>) {
        self.state().pages = pages.into();
    }
}

#[tonic::async_trait]
impl ActorReader for FakeControl {
    async fn get_atespace(&self, req: ateapi::GetAtespaceRequest) -> Result<(), Status> {
        let name = name_of(req.atespace.as_ref());
        let state = self.call("GetAtespace", &name)?;
        // atespace.go:75
        if !state.atespaces.contains(&name) {
            return Err(Status::not_found(format!("Atespace {name} not found")));
        }
        Ok(())
    }

    async fn get_actor_egress_policy(
        &self,
        req: ateapi::GetActorEgressPolicyRequest,
    ) -> Result<ateapi::EgressPolicy, Status> {
        let name = name_of(req.actor.as_ref());
        let state = self.call("GetActorEgressPolicy", &name)?;
        // egress_policy.go:63
        state
            .policies
            .get(&name)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("EgressPolicy for actor {name} not found")))
    }

    async fn get_actor(&self, req: ateapi::GetActorRequest) -> Result<ateapi::Actor, Status> {
        let name = name_of(req.actor.as_ref());
        let actor = self.call("GetActor", &name)?.actors.get(&name).cloned();
        self.held("GetActor").await;
        // actor.go:211
        actor.ok_or_else(|| no_actor(&name))
    }

    async fn list_actors(
        &self,
        req: ateapi::ListActorsRequest,
    ) -> Result<ateapi::ListActorsResponse, Status> {
        let options = req.options.unwrap_or_default();
        let subject = format!(
            "{} {} {:?}",
            req.atespace, options.page_size, options.page_token
        );
        let mut state = self.call("ListActors", &subject)?;
        if let Some(page) = state.pages.pop_front() {
            return Ok(page);
        }
        Ok(ateapi::ListActorsResponse {
            actors: state.actors.values().cloned().collect(),
            next_page_token: String::new(),
        })
    }
}

#[tonic::async_trait]
impl ActorWriter for FakeControl {
    async fn create_atespace(&self, req: ateapi::CreateAtespaceRequest) -> Result<(), Status> {
        let name = req
            .atespace
            .and_then(|a| a.metadata)
            .map(|m| m.name)
            .unwrap_or_default();
        let mut state = self.call("CreateAtespace", &name)?;
        // atespace.go:56
        if !state.atespaces.insert(name.clone()) {
            return Err(Status::already_exists(format!(
                "Atespace {name} already exists"
            )));
        }
        Ok(())
    }

    async fn create_actor_template(
        &self,
        req: ateapi::CreateActorTemplateRequest,
    ) -> Result<(), Status> {
        let name = req
            .actor_template
            .and_then(|t| t.metadata)
            .map(|m| m.name)
            .unwrap_or_default();
        let mut state = self.call("CreateActorTemplate", &name)?;
        // actor_template.go:53
        if !state.templates.insert(name.clone()) {
            return Err(Status::already_exists(format!(
                "ActorTemplate {name} already exists"
            )));
        }
        Ok(())
    }

    async fn create_actor(&self, req: ateapi::CreateActorRequest) -> Result<ateapi::Actor, Status> {
        let mut actor = req.actor.unwrap_or_default();
        let mut metadata = actor.metadata.take().unwrap_or_default();
        let name = metadata.name.clone();
        drop(self.call("CreateActor", &name)?);
        self.held("CreateActor").await;
        let mut state = self.state();
        // actor.go:153
        if state.actors.contains_key(&name) {
            return Err(Status::already_exists(format!(
                "Actor {name} already exists"
            )));
        }
        state.uids += 1;
        metadata.uid = format!("uid-{}", state.uids);
        actor.metadata = Some(metadata);
        // actor.go:126-129
        set_state(&mut actor, ActorState::Suspended);
        state.actors.insert(name, actor.clone());
        match state.create_answer_lost.take() {
            Some(status) => Err(status),
            None => Ok(actor),
        }
    }

    async fn create_actor_egress_policy(
        &self,
        req: ateapi::CreateActorEgressPolicyRequest,
    ) -> Result<(), Status> {
        let name = name_of(req.actor.as_ref());
        let mut state = self.call("CreateActorEgressPolicy", &name)?;
        // egress_policy.go:125
        if state.policies.contains_key(&name) {
            return Err(Status::already_exists("EgressPolicy already exists"));
        }
        state.uids += 1;
        let mut policy = req.egress_policy.unwrap_or_default();
        let metadata = policy.metadata.get_or_insert_default();
        metadata.uid = format!("uid-{}", state.uids);
        metadata.version = 1;
        state.policies.insert(name, policy);
        Ok(())
    }

    async fn update_actor_egress_policy(
        &self,
        req: ateapi::UpdateActorEgressPolicyRequest,
    ) -> Result<(), Status> {
        let name = name_of(req.actor.as_ref());
        let mut state = self.call("UpdateActorEgressPolicy", &name)?;
        let update = req.egress_policy.unwrap_or_default();
        let guard = update.metadata.unwrap_or_default();
        // egress_policy.go:131
        if guard.uid.is_empty() || guard.version == 0 {
            return Err(Status::invalid_argument(
                "EgressPolicy UID and version are required",
            ));
        }
        // egress_policy.go:123
        let policy = state
            .policies
            .get_mut(&name)
            .ok_or_else(|| Status::not_found("EgressPolicy not found"))?;
        let metadata = policy.metadata.get_or_insert_default();
        // egress_policy.go:127-129
        if guard.uid != metadata.uid {
            return Err(Status::aborted("EgressPolicy UID conflict"));
        }
        if guard.version != metadata.version {
            return Err(Status::aborted("EgressPolicy version conflict"));
        }
        metadata.version += 1;
        policy.rules = update.rules;
        Ok(())
    }

    async fn resume_actor(
        &self,
        req: ateapi::ResumeActorRequest,
    ) -> Result<ateapi::ResumeActorResponse, Status> {
        let name = name_of(req.actor.as_ref());
        let options = req.options.unwrap_or_default();
        let hangs = std::mem::take(&mut self.call("ResumeActor", &name)?.resume_hangs);
        if hangs {
            std::future::pending::<()>().await;
        }
        let (answer, wakeup) = {
            let mut state = self.state();
            let State { actors, agents, .. } = &mut *state;
            let actor = actors.get_mut(&name).ok_or_else(|| no_actor(&name))?;
            // workflow_resume.go:87
            check_guards(actor, &options.uid, options.version)?;
            let resumed = match state_of(actor) {
                // workflow_resume.go:91-93, 104-106: the actor as it is.
                ActorState::Running => false,
                // workflow_resume.go:135-143
                ActorState::Suspended | ActorState::Resuming => {
                    set_state(actor, ActorState::Running);
                    true
                }
                // workflow_resume.go:277-287
                other => {
                    return Err(Status::failed_precondition(format!(
                        "AssignWorker prerequisite not met for Actor: {name} (got: {other:?})"
                    )));
                }
            };
            let uid = actor.metadata.as_ref().map(|m| m.uid.clone());
            let answer = ateapi::ResumeActorResponse {
                actor: Some(actor.clone()),
                resumed,
            };
            (answer, agents.clone().filter(|_| resumed).zip(uid))
        };
        // The wakeup probe gets its 200 before the call returns.
        if let Some((agents, uid)) = wakeup {
            agents(name, uid).await;
        }
        match self.state().resume_answer_lost.take() {
            Some(status) => Err(status),
            None => Ok(answer),
        }
    }

    async fn suspend_actor(&self, req: ateapi::SuspendActorRequest) -> Result<(), Status> {
        let name = name_of(req.actor.as_ref());
        let options = req.options.unwrap_or_default();
        drop(self.call("SuspendActor", &name)?);
        self.held("SuspendActor").await;
        let mut state = self.state();
        let actor = state.actors.get_mut(&name).ok_or_else(|| no_actor(&name))?;
        // workflow_suspend.go:152
        check_guards(actor, &options.uid, options.version)?;
        match state_of(actor) {
            // workflow_suspend.go:114-116
            ActorState::Suspended => Ok(()),
            ActorState::Running | ActorState::Suspending => {
                set_state(actor, ActorState::Suspended);
                // workflow_suspend.go:193-206: a suspend makes a snapshot.
                let snapshots = &mut actor.status.get_or_insert_default().snapshots;
                snapshots.push(ateapi::Snapshot {
                    generation: 1 + snapshots.last().map_or(0, |s| s.generation),
                    ..Default::default()
                });
                Ok(())
            }
            // workflow_suspend.go:172-175
            other => Err(Status::failed_precondition(format!(
                "MarkSuspending prerequisite not met for Actor: {name} (got: {other:?})"
            ))),
        }
    }

    async fn revert_actor(&self, req: ateapi::RevertActorRequest) -> Result<(), Status> {
        let name = name_of(req.actor.as_ref());
        let options = req.options.unwrap_or_default();
        let mut state = self.call("RevertActor", &name)?;
        let actor = state.actors.get_mut(&name).ok_or_else(|| no_actor(&name))?;
        // workflow_revert.go:129
        check_guards(actor, &options.uid, options.version)?;
        match state_of(actor) {
            // workflow_revert.go:39-42, and 154-158 for a revert under way
            ActorState::Running | ActorState::Crashed | ActorState::Reverting => {
                set_state(actor, ActorState::Suspended);
                Ok(())
            }
            // workflow_revert.go:159-160
            other => Err(Status::failed_precondition(format!(
                "Actor {name} is not in a revertable state (got: {other:?})"
            ))),
        }
    }

    async fn delete_actor(&self, req: ateapi::DeleteActorRequest) -> Result<(), Status> {
        let name = name_of(req.actor.as_ref());
        let options = req.options.unwrap_or_default();
        let mut state = self.call("DeleteActor", &name)?;
        // workflow_delete.go:304
        let actor = state.actors.get(&name).ok_or_else(|| no_actor(&name))?;
        // actor.go:463
        check_guards(actor, &options.uid, options.version)?;
        state.policies.remove(&name);
        state.actors.remove(&name);
        match state.delete_answer_lost.take() {
            Some(status) => Err(status),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use tonic::Code;

    use super::*;

    fn a1() -> Option<ateapi::ObjectRef> {
        Some(ateapi::ObjectRef {
            name: "a1".to_string(),
            ..Default::default()
        })
    }

    /// The fake with the actor `a1` in `state`: `uid-1` at version 1.
    fn with_a1(state: ActorState) -> FakeControl {
        let fake = FakeControl::default();
        fake.add_actor("a1", "t1", state);
        fake
    }

    #[tokio::test]
    async fn delete_actor_checks_the_uid_of_its_options_and_removes_nothing_for_another() {
        let fake = with_a1(ActorState::Suspended);
        let delete = |uid: &str| ateapi::DeleteActorRequest {
            actor: a1(),
            options: Some(ateapi::DeleteOptions {
                uid: uid.to_string(),
                ..Default::default()
            }),
        };
        let err = fake.delete_actor(delete("uid-9")).await.unwrap_err();
        assert_eq!(err.code(), Code::Aborted);
        assert_eq!(err.message(), "Actor a1 does not have uid uid-9");
        assert_eq!(fake.actor_state("a1"), Some(ActorState::Suspended));
        fake.delete_actor(delete("uid-1")).await.unwrap();
        assert_eq!(fake.actor_state("a1"), None);
        let err = fake.delete_actor(delete("uid-1")).await.unwrap_err();
        assert_eq!(err.code(), Code::NotFound);
    }

    /// One poll of `call` gives no answer: it waits.
    async fn waits<T>(call: &mut (impl Future<Output = T> + Unpin)) {
        tokio::select! {
            biased;
            _ = call => panic!("the call did not wait"),
            () = std::future::ready(()) => {}
        }
    }

    #[test]
    fn a_guard_checks_the_uid_and_then_the_version() {
        let actor = with_a1(ActorState::Running).state().actors["a1"].clone();
        let other_uid = "Actor a1 does not have uid uid-2";
        let other_version = "Actor a1 is not at version 2, please retry";
        for (uid, version, refusal) in [
            ("", 0, None),
            ("uid-1", 1, None),
            ("uid-2", 0, Some(other_uid)),
            ("", 2, Some(other_version)),
            // `../store/store.go:481-489`: the uid is the first check.
            ("uid-2", 2, Some(other_uid)),
        ] {
            let checked = check_guards(&actor, uid, version);
            let refused = checked.as_ref().err().map(|s| (s.code(), s.message()));
            let expected = refusal.map(|text| (Code::Aborted, text));
            assert_eq!(refused, expected, "{uid:?} {version}");
        }
    }

    #[tokio::test]
    async fn a_held_get_actor_answers_with_the_actor_from_before_its_wait() {
        let fake = with_a1(ActorState::Running);
        let get = || fake.get_actor(ateapi::GetActorRequest { actor: a1() });
        let held = fake.hold_next("GetActor");
        let mut read = get();
        waits(&mut read).await;
        fake.set_actor_state("a1", ActorState::Suspended);
        drop(held);
        assert_eq!(state_of(&read.await.unwrap()), ActorState::Running);
        // The next call does not wait.
        assert_eq!(state_of(&get().await.unwrap()), ActorState::Suspended);
    }

    #[tokio::test]
    async fn a_held_suspend_actor_checks_its_guards_after_its_wait() {
        let fake = with_a1(ActorState::Running);
        let held = fake.hold_next("SuspendActor");
        let mut suspended = fake.suspend_actor(ateapi::SuspendActorRequest {
            actor: a1(),
            options: Some(ateapi::SuspendOptions {
                version: 1,
                ..Default::default()
            }),
        });
        waits(&mut suspended).await;
        // The call is in the list before it waits.
        assert_eq!(fake.take_calls(), ["SuspendActor a1"]);
        // Another writer: the actor is at version 2.
        fake.set_actor_state("a1", ActorState::Running);
        drop(held);
        assert_eq!(suspended.await.unwrap_err().code(), Code::Aborted);
        assert_eq!(fake.actor_state("a1"), Some(ActorState::Running));
    }

    #[tokio::test]
    async fn a_resume_whose_answer_is_lost_resumes_the_actor() {
        let fake = with_a1(ActorState::Suspended);
        let resume = || {
            fake.resume_actor(ateapi::ResumeActorRequest {
                actor: a1(),
                ..Default::default()
            })
        };
        fake.lose_next_resume_answer(Status::unavailable("no connection"));
        assert_eq!(resume().await.unwrap_err().code(), Code::Unavailable);
        assert_eq!(fake.actor_state("a1"), Some(ActorState::Running));
        // The answer of the next call comes.
        resume().await.unwrap();
    }

    #[tokio::test]
    async fn a_resume_that_runs_makes_a_new_activation_and_the_end_of_the_boot_ends_it() {
        let fake = with_a1(ActorState::Suspended);
        let resume = || {
            fake.resume_actor(ateapi::ResumeActorRequest {
                actor: a1(),
                ..Default::default()
            })
        };
        assert_eq!(fake.activation("a1"), "");
        let first = resume().await.unwrap();
        let made = fake.activation("a1");
        assert!(first.resumed && !made.is_empty());
        assert_eq!(activation_of(first.actor.as_ref().unwrap()), made);
        // An actor that runs: the answer has it as it is.
        let again = resume().await.unwrap();
        assert!(!again.resumed);
        assert_eq!(again.actor, first.actor);

        // The next boot is another activation, after each end of a boot
        // and for a resume that goes on with a RESUMING actor.
        let mut all = vec![made];
        for ended in [
            ActorState::Suspended,
            ActorState::Crashed,
            ActorState::Resuming,
        ] {
            match ended {
                ActorState::Suspended => fake
                    .suspend_actor(ateapi::SuspendActorRequest {
                        actor: a1(),
                        options: None,
                    })
                    .await
                    .unwrap(),
                ActorState::Crashed => {
                    fake.set_actor_state("a1", ended);
                    assert_eq!(fake.activation("a1"), "");
                    fake.revert_actor(ateapi::RevertActorRequest {
                        actor: a1(),
                        options: None,
                    })
                    .await
                    .unwrap();
                }
                _ => fake.set_actor_state("a1", ended),
            }
            assert_eq!(fake.activation("a1"), "", "{ended:?}");
            assert!(resume().await.unwrap().resumed, "{ended:?}");
            let next = fake.activation("a1");
            assert!(!next.is_empty() && !all.contains(&next), "{ended:?}");
            all.push(next);
        }
    }
}
