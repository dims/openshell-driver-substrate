// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! An in-memory `ateapi.Control` for tests. It keeps the rules of ate-api-server
//! that the driver's sequences depend on. Each rule names its source in
//! Substrate at the commit in `substrate.rev`, under
//! `cmd/ateapi/internal/controlapi`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use tonic::Status;

use crate::ateapi::{self, ActorState};
use crate::substrate::{ActorReader, ActorWriter};

/// What the golden snapshot of every template does.
#[derive(Default)]
pub enum Golden {
    /// The tag is there at the first `GetActorTemplate`.
    #[default]
    Ready,
    /// This many `GetActorTemplate` calls see no tag, the next one does.
    ReadyAfter(usize),
    /// The build failed with this message.
    Failed(String),
    /// The build does not end.
    Never,
}

#[derive(Default)]
struct State {
    atespaces: BTreeSet<String>,
    /// Template name to the `GetActorTemplate` calls it has answered.
    templates: BTreeMap<String, usize>,
    actors: BTreeMap<String, ateapi::Actor>,
    /// Actor name to its egress policy.
    policies: BTreeMap<String, ateapi::EgressPolicy>,
    uids: u64,
    golden: Golden,
    /// RPC to the answers a test set for its next calls, oldest first.
    failures: HashMap<&'static str, VecDeque<Status>>,
    /// RPC to what a test does right before its next call.
    hooks: HashMap<&'static str, Hook>,
    pages: VecDeque<ateapi::ListActorsResponse>,
    calls: Vec<String>,
}

type Hook = Box<dyn FnOnce(&FakeControl) + Send>;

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
/// (`api/ateapi/v1/ateapi.proto:1056-1057`).
fn set_state(actor: &mut ateapi::Actor, state: ActorState) {
    let status = actor.status.get_or_insert_default();
    status.state = state as i32;
    status.crash = (state == ActorState::Crashed).then(|| ateapi::ActorCrash {
        message: CRASH_MESSAGE.to_string(),
        ..Default::default()
    });
    actor.metadata.get_or_insert_default().version += 1;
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

    pub fn set_golden(&self, golden: Golden) {
        self.state().golden = golden;
    }

    pub fn has_template(&self, name: &str) -> bool {
        self.state().templates.contains_key(name)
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

    /// The rules of the actor's egress policy.
    pub fn policy_rules(&self, actor: &str) -> Option<Vec<ateapi::EgressRule>> {
        self.state().policies.get(actor).map(|p| p.rules.clone())
    }

    pub fn actor_state(&self, name: &str) -> Option<ActorState> {
        self.state().actors.get(name).map(state_of)
    }

    /// What Substrate does with an actor on its own: a crash, an operator's
    /// resume.
    pub fn set_actor_state(&self, name: &str, state: ActorState) {
        set_state(self.state().actors.get_mut(name).unwrap(), state);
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

    async fn get_actor_template(
        &self,
        req: ateapi::GetActorTemplateRequest,
    ) -> Result<ateapi::ActorTemplate, Status> {
        let name = name_of(req.actor_template.as_ref());
        let mut state = self.call("GetActorTemplate", &name)?;
        let state = &mut *state;
        // actor_template.go:91
        let answered = state
            .templates
            .get_mut(&name)
            .ok_or_else(|| Status::not_found(format!("ActorTemplate {name} not found")))?;
        let tagged = ateapi::GoldenSnapshotStatus {
            golden_tag: Some(ateapi::ObjectRef {
                name: format!("{name}-golden"),
                ..Default::default()
            }),
            ..Default::default()
        };
        let golden = match &state.golden {
            Golden::Ready => Some(tagged),
            Golden::ReadyAfter(polls) if *answered >= *polls => Some(tagged),
            Golden::ReadyAfter(_) | Golden::Never => None,
            Golden::Failed(message) => Some(ateapi::GoldenSnapshotStatus {
                error_message: message.clone(),
                ..Default::default()
            }),
        };
        *answered += 1;
        Ok(ateapi::ActorTemplate {
            metadata: Some(ateapi::ResourceMetadata {
                name,
                ..Default::default()
            }),
            status: Some(ateapi::ActorTemplateStatus {
                golden_snapshot_status: golden,
            }),
            ..Default::default()
        })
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
        let state = self.call("GetActor", &name)?;
        // actor.go:211
        state
            .actors
            .get(&name)
            .cloned()
            .ok_or_else(|| no_actor(&name))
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
        if state.templates.contains_key(&name) {
            return Err(Status::already_exists(format!(
                "ActorTemplate {name} already exists"
            )));
        }
        state.templates.insert(name, 0);
        Ok(())
    }

    async fn delete_actor_template(
        &self,
        req: ateapi::DeleteActorTemplateRequest,
    ) -> Result<(), Status> {
        let name = name_of(req.actor_template.as_ref());
        self.call("DeleteActorTemplate", &name)?
            .templates
            .remove(&name);
        Ok(())
    }

    async fn create_actor(&self, req: ateapi::CreateActorRequest) -> Result<(), Status> {
        let mut actor = req.actor.unwrap_or_default();
        let mut metadata = actor.metadata.take().unwrap_or_default();
        let name = metadata.name.clone();
        let mut state = self.call("CreateActor", &name)?;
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
        state.actors.insert(name, actor);
        Ok(())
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

    async fn resume_actor(&self, req: ateapi::ResumeActorRequest) -> Result<(), Status> {
        let name = name_of(req.actor.as_ref());
        let options = req.options.unwrap_or_default();
        let mut state = self.call("ResumeActor", &name)?;
        let actor = state.actors.get_mut(&name).ok_or_else(|| no_actor(&name))?;
        // workflow_resume.go:87
        check_guards(actor, &options.uid, options.version)?;
        match state_of(actor) {
            // workflow_resume.go:91-93
            ActorState::Running => Ok(()),
            ActorState::Suspended | ActorState::Resuming => {
                set_state(actor, ActorState::Running);
                Ok(())
            }
            // workflow_resume.go:254-264
            other => Err(Status::failed_precondition(format!(
                "AssignWorker prerequisite not met for Actor: {name} (got: {other:?})"
            ))),
        }
    }

    async fn suspend_actor(&self, req: ateapi::SuspendActorRequest) -> Result<(), Status> {
        let name = name_of(req.actor.as_ref());
        let options = req.options.unwrap_or_default();
        let mut state = self.call("SuspendActor", &name)?;
        let actor = state.actors.get_mut(&name).ok_or_else(|| no_actor(&name))?;
        // workflow_suspend.go:152
        check_guards(actor, &options.uid, options.version)?;
        match state_of(actor) {
            // workflow_suspend.go:114-116
            ActorState::Suspended => Ok(()),
            ActorState::Running | ActorState::Suspending => {
                set_state(actor, ActorState::Suspended);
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
        let mut state = self.call("DeleteActor", &name)?;
        state.policies.remove(&name);
        // workflow_delete.go:277
        state
            .actors
            .remove(&name)
            .map(|_| ())
            .ok_or_else(|| no_actor(&name))
    }
}
