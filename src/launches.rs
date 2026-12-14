// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The instance of each sandbox in OpenShell's supervisor pool. The actor
//! of a sandbox runs the sandbox only: its supervisor is an instance in a
//! member of the pool, which the gateway hosts. A boot of the actor has one
//! instance, under a route that no other boot has. The sandbox dials the
//! front of the pool through the relay of its agent, and the front asks the
//! driver which member has the route (`admit`).
//!
//! The registry has the launch of the current boot of each actor, and each
//! decision here reads it: a result that comes late changes nothing for a
//! later boot.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use openshell_core::driver_utils::{
    WORKSPACE_VALIDATION_ERROR_CONTEXT, WORKSPACE_VALIDATION_FAILED_MESSAGE,
};
use openshell_sandbox_backend::runtime_routed::validate_route_handle;
use openshell_supervisor_control::{
    InstanceOwner, InstanceSupervision, LaunchError, ObservedInstance, SandboxInstancePhaseReport,
    SandboxInstanceStatusReport, SharedSupervision,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tonic::{Code, Status};
use wire::{Manifest, Relay};

use crate::ateapi::{self, ActorState};
use crate::layout::CONTROL_ADDRESS;
use crate::leaf::{self, Issuer};
use crate::plan::Launch;
use crate::registry::{LaunchState, Launched, Registry, Unreadable};
use crate::tickets::Tickets;
use crate::watch::Notices;

/// After the pool took a launch, the reply to the agent waits this long
/// for the first report of the instance from its member: the sandbox dials
/// the member right after the reply.
const FIRST_READING: Duration = Duration::from_secs(3);
const READING_POLL: Duration = Duration::from_millis(50);

/// The time between two readings of the instance of a boot.
const VERDICT_POLL: Duration = Duration::from_secs(1);
/// An instance that no member hosts for this long does not come back.
const ABSENT_LIMIT: Duration = Duration::from_secs(30);

/// The reason of the platform event for an instance that failed.
const VERDICT_REASON: &str = "SupervisorFailed";
pub(crate) const SUPERVISOR_FAILED: &str = "the supervisor of the sandbox failed";
pub(crate) const NOT_HOSTED: &str = "the supervisor pool does not host the sandbox";

/// The front of the supervisor pool, as the relay of an agent reaches it.
#[derive(Clone, Debug)]
pub struct Front {
    pub host: String,
    pub port: u16,
    /// The only trust root of the relay's TLS.
    pub ca_pem: String,
}

/// Where the front sends the connections of a route.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Admitted {
    /// The runtime listener of the member that has the instance.
    pub address: String,
    /// The term of that member for the instance.
    pub epoch: u64,
    pub owner: String,
}

/// What the driver says about a route that the front has in use: one with
/// an open in progress or with a pair.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Term {
    /// The route of the current boot of an actor. `epoch` and `owner` are
    /// the ones of `Admitted`, when the pool names an owner now.
    Live {
        epoch: Option<u64>,
        owner: Option<String>,
    },
    /// No boot has the route, and none gets it again.
    Gone,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Terms {
    /// This process of the driver.
    pub boot: String,
    /// Grows with each answer of this process.
    pub revision: u64,
    pub routes: BTreeMap<String, Term>,
}

pub struct Launches {
    supervision: SharedSupervision,
    pub(crate) registry: Arc<Registry>,
    pub(crate) tickets: Arc<Tickets>,
    pub(crate) notices: Notices,
    issuer: Issuer,
    front: Front,
    boot: String,
    revision: AtomicU64,
}

/// A name of the process that has an instance, which says nothing about
/// the process.
fn owner_tag(owner: &InstanceOwner) -> String {
    let mut hash = Sha256::new();
    hash.update(owner.member_id.as_bytes());
    hash.update([0]);
    hash.update(owner.process_id.as_bytes());
    leaf::hex(&hash.finalize()[..8])
}

/// What the pool says about the instance of `sandbox`, as a word.
fn reading(observed: &ObservedInstance, sandbox: &str) -> &'static str {
    match observed {
        ObservedInstance::NoHost => "no_host",
        ObservedInstance::Pending => "pending",
        ObservedInstance::Absent => "absent",
        ObservedInstance::Reported(status) if status.sandbox_id != sandbox => {
            "reported:another_sandbox"
        }
        ObservedInstance::Reported(status) => {
            match SandboxInstanceStatusReport::from_proto(status).phase {
                SandboxInstancePhaseReport::Prepared => "reported:prepared",
                SandboxInstancePhaseReport::Starting => "reported:starting",
                SandboxInstancePhaseReport::Supervising => "reported:supervising",
                SandboxInstancePhaseReport::Stopping => "reported:stopping",
                SandboxInstancePhaseReport::Exited { .. } => "reported:exited",
                SandboxInstancePhaseReport::Failed { .. } => "reported:failed",
            }
        }
    }
}

/// What Substrate says about the boot of a launch.
enum Boot {
    /// The actor of the launch runs.
    Runs,
    /// The boot is over, and why.
    Over(&'static str),
    /// The actor of the launch is in a state that says neither.
    Unsettled(ActorState),
}

/// The boot of a launch of the actor `uid`. `listed` is the uid and the
/// state of the actor that Substrate has under the name, if it has one.
fn boot(uid: &str, listed: Option<(&str, ActorState)>) -> Boot {
    match listed {
        None => Boot::Over("the actor is gone"),
        Some((listed, _)) if listed != uid => Boot::Over("the name has a later actor"),
        Some((_, ActorState::Suspended)) => Boot::Over("the actor is suspended"),
        Some((_, ActorState::Crashed)) => Boot::Over("the actor crashed"),
        Some((_, ActorState::Running)) => Boot::Runs,
        Some((_, state)) => Boot::Unsettled(state),
    }
}

fn uid_and_state(actor: &ateapi::Actor) -> (&str, ActorState) {
    let uid = actor.metadata.as_ref().map_or("", |m| m.uid.as_str());
    let state = actor.status.as_ref().map(|s| s.state());
    (uid, state.unwrap_or_default())
}

/// What one read of an actor says for `boot`: nothing for a name with no
/// actor. An error for a read that does not say.
fn listed<'a>(
    read: Result<&'a ateapi::Actor, &'a Status>,
) -> Result<Option<(&'a str, ActorState)>, &'a Status> {
    match read {
        Ok(actor) => Ok(Some(uid_and_state(actor))),
        Err(status) if status.code() == Code::NotFound => Ok(None),
        Err(status) => Err(status),
    }
}

/// The launch of an actor as the registry had it before a call read the
/// actor: its route, in any state, and true while its boot was not over. A
/// stop or a start takes it before its read, and ends at `Since::Changed`.
/// It goes on for `Since::Same`. It goes on for `Since::Over` too: a stop
/// then reverts a crashed actor and sends no call for a suspended one, and
/// a start resumes the actor, after a revert of a crashed one.
///
/// Limits:
/// - A delete and a create of the name remove the record of the launch.
///   For a call that saw no launch, a launch that began and went with its
///   actor in between does not show. `Registry::put` of a start runs
///   before the check: a start that the check refuses can make the entry
///   of a deleted name again.
/// - The check and the call that follows it are two steps. A suspend and
///   a revert name the version of the read, so Substrate refuses one for
///   an actor that changed in between. A resume names the uid only, and
///   reaches an actor that changed.
/// - A question of an agent says which actor asks, and not which boot of
///   it: each one counts as one of the boot of the start that holds the
///   ticket. A start arms its ticket before ResumeActor, so a question of
///   an earlier boot that comes then takes the ticket, and `Launches::launch`
///   writes a `launching` record before the guest of the new boot exists.
/// - A stop that finds the launch `launching` leaves no mark. The end of
///   `Launches::launch` makes the launch `launched`, and the front gets its
///   route, while that stop is under way.
/// - A start gets its ticket before `Launches::stopping`, and the ticket takes
///   the place of the report of an agent. When `Launches::stopping` then
///   refuses the start, the registry and the launch are as before, and
///   that report is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen(Option<(String, bool)>);

/// What the boot that a call saw before its read is at a later time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Since {
    /// The boot is the one that the call saw: the registry has no launch
    /// as before, or the launch with that route, live or not as before.
    Same,
    /// The boot that the call saw is over: the launch with that route is
    /// `retired` now, and the read shows the actor of the launch suspended
    /// or crashed.
    Over,
    /// A launch began or ended, and the read does not say which boot it
    /// is of.
    Changed,
}

impl Seen {
    /// What the boot is when the registry has `now`, for the read `read`
    /// of the call.
    fn since(&self, now: Option<&Launched>, read: &ateapi::Actor) -> Since {
        match (&self.0, now) {
            (None, None) => Since::Same,
            (Some((route, live)), Some(now)) if *route == now.route => {
                let (uid, state) = uid_and_state(read);
                let no_boot = matches!(state, ActorState::Suspended | ActorState::Crashed);
                match (*live, now.state != LaunchState::Retired) {
                    (true, false) if now.actor_uid == uid && no_boot => Since::Over,
                    (before, after) if before == after => Since::Same,
                    _ => Since::Changed,
                }
            }
            _ => Since::Changed,
        }
    }
}

/// A stop of the boot of an actor that is under way. `stopped` or `failed`
/// says what became of the actor. A stop that ends with neither changes no
/// record: a launch that is `stopping` stays so.
#[must_use]
pub struct Stop {
    launches: Arc<Launches>,
    actor: String,
    /// The uid of the actor that the stop ends.
    uid: String,
    /// The launch of the boot: `stopping`, or `launching` when the pool
    /// did not answer for it yet.
    launch: Option<Launched>,
}

impl Stop {
    /// The actor that the calls of the stop go to: the one of the launch,
    /// or the one that the driver read before the stop when the boot has
    /// no launch.
    pub fn actor_uid(&self) -> &str {
        &self.uid
    }

    /// The boot has a launch.
    pub fn has_launch(&self) -> bool {
        self.launch.is_some()
    }

    /// The actor stopped: the boot is over, and the pool stops its
    /// instance. A later launch of the name stays as it is.
    pub fn stopped(mut self, why: &str) {
        if let Some(launch) = self.launch.take() {
            self.launches.retire_route(&self.actor, &launch.route, why);
        }
    }

    /// The calls of the stop failed with `cause`, and `read` is one read
    /// of the actor after them. The boot of an actor that runs goes on:
    /// its launch is `launched` again. The boot of an actor that is
    /// suspended, crashed, gone or a later one of the name is over. Any
    /// other read says neither, and the launch stays `stopping`.
    pub fn failed(mut self, read: Result<&ateapi::Actor, &Status>, cause: &str) {
        let Some(launch) = self.launch.take() else {
            return;
        };
        let listed = match listed(read) {
            Ok(listed) => listed,
            Err(status) => {
                let cause = format!("{cause}; no read of the actor: {}", status.message());
                self.left(&launch, &cause);
                return;
            }
        };
        match boot(&launch.actor_uid, listed) {
            Boot::Over(why) => self.launches.retire_route(&self.actor, &launch.route, why),
            Boot::Unsettled(state) => {
                let cause = format!("{cause}; the actor is {}", state.as_str_name());
                self.left(&launch, &cause);
            }
            Boot::Runs => {
                let (registry, stopping) = (&self.launches.registry, [LaunchState::Stopping]);
                let route = &launch.route;
                match registry.move_launch(&self.actor, route, &stopping, LaunchState::Launched) {
                    Ok(Some(_)) => {
                        tracing::info!(route = %route, "stop failed: the launch is live again");
                    }
                    // The launch was not `stopping`, or the boot ended.
                    Ok(None) => {}
                    Err(err) => {
                        let actor = &self.actor;
                        tracing::warn!(actor, %err, "the driver did not keep that a launch is live again");
                    }
                }
            }
        }
    }

    /// The launch stays `stopping`. `reconcile` ends that when the boot is
    /// over. For an actor that runs, only the next stop or start of the
    /// sandbox does (`LaunchState::Stopping`).
    fn left(&self, launch: &Launched, cause: &str) {
        let now = self.launches.registry.launch(&self.actor);
        let stopping =
            now.is_some_and(|now| now.route == launch.route && now.state == LaunchState::Stopping);
        if stopping {
            tracing::warn!(
                actor = %self.actor,
                route = %launch.route,
                cause = %cause,
                "stop failed: the launch stays stopping"
            );
        }
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        if let Some(launch) = self.launch.take() {
            self.left(&launch, "the stop ended before its calls did");
        }
    }
}

/// What the watcher of a boot does at a poll.
enum Poll {
    Read,
    /// A stop of the boot is under way.
    Wait,
    /// The boot is over, or its failure is known.
    End,
}

/// What a reading of an instance that the pool does not supervise means.
#[derive(Debug, PartialEq, Eq)]
enum Gone {
    /// The member reports the end of the instance: the text for the
    /// sandbox, which is not the text of the member.
    Ended(String),
    /// No member hosts the instance.
    Absent,
    /// The pool knows nothing now.
    Unknown,
}

fn gone(observed: &ObservedInstance, sandbox: &str) -> Gone {
    match observed {
        ObservedInstance::Reported(status) if status.sandbox_id == sandbox => {
            match SandboxInstanceStatusReport::from_proto(status).phase {
                SandboxInstancePhaseReport::Failed { error }
                    if error.contains(WORKSPACE_VALIDATION_ERROR_CONTEXT) =>
                {
                    Gone::Ended(WORKSPACE_VALIDATION_FAILED_MESSAGE.to_string())
                }
                SandboxInstancePhaseReport::Failed { .. } => {
                    Gone::Ended(SUPERVISOR_FAILED.to_string())
                }
                SandboxInstancePhaseReport::Exited { exit_code } => Gone::Ended(format!(
                    "the sandbox instance ended with exit code {exit_code}"
                )),
                _ => Gone::Unknown,
            }
        }
        ObservedInstance::Reported(_) | ObservedInstance::Absent => Gone::Absent,
        ObservedInstance::Pending | ObservedInstance::NoHost => Gone::Unknown,
    }
}

impl Launches {
    #[must_use]
    pub fn new(
        supervision: SharedSupervision,
        registry: Arc<Registry>,
        tickets: Arc<Tickets>,
        notices: Notices,
        issuer: Issuer,
        front: Front,
    ) -> Arc<Self> {
        Arc::new(Self {
            supervision,
            registry,
            tickets,
            notices,
            issuer,
            front,
            boot: leaf::hex(&leaf::random::<8>()),
            revision: AtomicU64::new(0),
        })
    }

    /// The pool stops the instance of `route`.
    pub fn withdraw(&self, route: &str, why: &str) {
        tracing::info!(route = %route, why = %why, "withdraw");
        self.supervision.withdraw(route);
    }

    /// A stop of the boot of `actor` begins, after the read `read` of the
    /// actor: a launch that is `launched` is `stopping`. `admit` refuses
    /// the route, and an end of the instance is no failure of the sandbox.
    /// The front keeps the connections that the sandbox has, and the pool
    /// keeps the instance: the actor still runs. The stop has the launch
    /// from the call of the registry that makes the change. A launch that
    /// is `retired` stays so, and the stop has no launch.
    ///
    /// `seen` is `Launches::seen` from before that read. Nothing, and no
    /// change, for `Since::Changed`.
    pub fn stopping(
        self: &Arc<Self>,
        actor: &str,
        read: &ateapi::Actor,
        seen: &Seen,
    ) -> std::io::Result<Option<Stop>> {
        let mut boot = None;
        // An actor with no launch has no boot.
        let mut since = seen.since(None, read);
        self.registry.change_launch(actor, |launch| {
            since = seen.since(Some(launch), read);
            match launch.state {
                _ if since == Since::Changed => None,
                LaunchState::Launched => {
                    let stopping = Launched {
                        state: LaunchState::Stopping,
                        ..launch.clone()
                    };
                    boot = Some(stopping.clone());
                    Some(stopping)
                }
                LaunchState::Stopping | LaunchState::Launching => {
                    boot = Some(launch.clone());
                    None
                }
                LaunchState::Retired => None,
            }
        })?;
        if since == Since::Changed {
            return Ok(None);
        }
        let of_launch = boot.as_ref().map(|launch| launch.actor_uid.clone());
        Ok(Some(Stop {
            launches: self.clone(),
            actor: actor.to_string(),
            uid: of_launch.unwrap_or_else(|| uid_and_state(read).0.to_string()),
            launch: boot,
        }))
    }

    /// The launch of `actor` as the registry has it, for a call that reads
    /// the actor next.
    #[must_use]
    pub fn seen(&self, actor: &str) -> Seen {
        let launch = self.registry.launch(actor);
        Seen(launch.map(|launch| (launch.route, launch.state != LaunchState::Retired)))
    }

    /// What the boot that a call saw of `actor` is now, for the read `read`
    /// of the call.
    #[must_use]
    pub fn since(&self, actor: &str, seen: &Seen, read: &ateapi::Actor) -> Since {
        seen.since(self.registry.launch(actor).as_ref(), read)
    }

    /// The boot of `actor` with a launch is over, whatever its state: the
    /// pool stops its instance.
    pub fn retire(&self, actor: &str, why: &str) {
        let launch = self.registry.launch(actor);
        if let Some(launch) = launch.filter(|launch| launch.state != LaunchState::Retired) {
            self.retire_route(actor, &launch.route, why);
        }
    }

    /// The boot of `route` is over: the pool stops its instance. Nothing
    /// for a launch of `actor` with another route, and for one that is
    /// `retired`.
    pub fn retire_launch(&self, actor: &str, route: &str, why: &str) {
        let launch = self.registry.launch(actor);
        let goes_on =
            |launch: Launched| launch.route == route && launch.state != LaunchState::Retired;
        if launch.is_some_and(goes_on) {
            self.retire_route(actor, route, why);
        }
    }

    /// The resume of a start of the actor `(actor, uid)` failed, and `read`
    /// is one read of the actor after it. `route` is the one of the launch
    /// of that start. The boot of an actor that is suspended, crashed, gone
    /// or a later one of the name is over. Any other read changes no
    /// record: the actor can run on the launch, and `reconcile` ends the
    /// launch when its boot is over.
    pub fn start_failed(
        &self,
        actor: &str,
        uid: &str,
        route: &str,
        read: Result<&ateapi::Actor, &Status>,
    ) {
        let Ok(listed) = listed(read) else {
            return;
        };
        match boot(uid, listed) {
            Boot::Over(why) => self.retire_launch(actor, route, why),
            Boot::Unsettled(state) if self.current(actor, route) => {
                let state = state.as_str_name();
                tracing::warn!(actor, route, state, "start failed: the launch stays live");
            }
            Boot::Unsettled(_) | Boot::Runs => {}
        }
    }

    /// The pool gets the withdrawal of the route of each `retired` launch
    /// again, at the start of the driver: the pool keeps a withdrawal in
    /// memory only, and the process before this one can have ended before
    /// the gateway removed the record of the instance. A route whose
    /// record is gone is not covered: the launch of a later boot took the
    /// place of the record, or the record went with its actor, and the
    /// driver ended before the gateway removed the record of the instance.
    pub fn withdraw_retired(&self) {
        for (_, launch) in self.registry.launches() {
            if launch.state == LaunchState::Retired {
                self.withdraw(&launch.route, "the driver started again");
            }
        }
    }

    /// `route` is the one of the current boot of `actor`, and no stop of
    /// that boot began.
    fn current(&self, actor: &str, route: &str) -> bool {
        let live = [LaunchState::Launching, LaunchState::Launched];
        let launch = self.registry.launch(actor);
        launch.is_some_and(|launch| launch.route == route && live.contains(&launch.state))
    }

    /// The boot of `route` is over.
    fn retire_route(&self, actor: &str, route: &str, why: &str) {
        let from = [
            LaunchState::Launching,
            LaunchState::Launched,
            LaunchState::Stopping,
        ];
        let retired = self
            .registry
            .move_launch(actor, route, &from, LaunchState::Retired);
        if let Err(err) = retired {
            tracing::warn!(actor, %err, "the driver did not keep the end of a launch");
        }
        self.withdraw(route, why);
    }

    /// The instance of the boot of the actor `(actor, uid)` that asked with
    /// `launch`: the pool has it when this returns the manifest of the
    /// agent. The workload starts in `workdir`, and `tls_spki` names the key
    /// that the relay of the agent dials the front with. The record of the
    /// launch is on the disk before the pool gets the registration. A
    /// launch whose start ended changes no record and gives `OVER`.
    pub async fn launch(
        self: &Arc<Self>,
        actor: &str,
        uid: &str,
        launch: &Launch,
        workdir: &str,
        tls_spki: &str,
    ) -> Result<Manifest, String> {
        let key = leaf::spki_der(tls_spki)?;
        let leaf = self
            .issuer
            .sign(&key)
            .map_err(|e| format!("the driver signed no client certificate: {e}"))?;
        let (route, sandbox) = (launch.route.as_str(), launch.sandbox_id.as_str());
        let record = Launched {
            sandbox_id: sandbox.to_string(),
            actor_uid: uid.to_string(),
            generation: launch.generation.clone(),
            route: route.to_string(),
            leaf_sha256: leaf.sha256,
            tls_spki: tls_spki.to_string(),
            workdir: workdir.to_string(),
            state: LaunchState::Launching,
            failure: None,
        };
        let log = |result: &str| {
            tracing::info!(sandbox = %sandbox, route = %route, result = %result, "launch result");
        };
        // While the start of this launch is under way, and no later one of
        // the actor: a launch that comes after its start ended does not
        // take the place of the launch of the start after it.
        let put = self.tickets.while_held(actor, uid, &launch.generation, || {
            let before = self.registry.put_launch(actor, record)?;
            if let Some(before) = before.filter(|before| before.state != LaunchState::Retired) {
                self.withdraw(&before.route, "a later boot");
            }
            Ok::<(), std::io::Error>(())
        });
        let Some(put) = put else {
            log("the boot is over");
            return Err(OVER.to_string());
        };
        put.map_err(|e| format!("the driver did not keep the launch: {e}"))?;
        tracing::info!(
            sandbox = %sandbox,
            route = %route,
            generation = %launch.generation,
            "launch"
        );
        let registration = launch.registration(workdir);
        let persist = |_material| async { Ok::<(), Infallible>(()) };
        let placed = self.supervision.launch(&registration, persist).await;
        drop(registration);
        // The pool forgets a withdrawal of the route when it takes the
        // launch, so one that came during the call goes again.
        if !self.current(actor, route) {
            self.withdraw(route, "the launch came back after its boot");
            log("the boot is over");
            return Err(OVER.to_string());
        }
        if let Err(error) = placed {
            let cause = match error {
                LaunchError::Invalid(error) => format!("the registration is not valid: {error}"),
                LaunchError::Persist(never) => match never {},
                LaunchError::Unplaced(text) => text,
                LaunchError::Refused(error) => error.to_string(),
            };
            self.retire_route(actor, route, "the pool did not take the launch");
            log(&format!("failed: {cause}"));
            return Err(format!(
                "the supervisor pool did not take the sandbox: {cause}"
            ));
        }
        let (waited, reading) = self.first_reading(route, sandbox).await;
        tracing::info!(
            wait_ms = %waited.as_millis(),
            reading = %reading,
            sandbox = %sandbox,
            route = %route,
            "launch"
        );
        // The start of the boot goes on, and the boot is not over.
        let launched = self.tickets.while_held(actor, uid, &launch.generation, || {
            let launching = [LaunchState::Launching];
            self.registry
                .move_launch(actor, route, &launching, LaunchState::Launched)
        });
        if !matches!(launched, Some(Ok(Some(_)))) {
            self.retire_route(actor, route, "the start of the boot ended");
            log("the boot is over");
            return Err(OVER.to_string());
        }
        tokio::spawn(self.clone().watch(
            actor.to_string(),
            route.to_string(),
            sandbox.to_string(),
            launch.generation.clone(),
        ));
        log("launched");
        Ok(launch.manifest(Relay {
            listen: CONTROL_ADDRESS,
            host: self.front.host.clone(),
            port: self.front.port,
            ca_pem: self.front.ca_pem.clone(),
            cert_pem: leaf.pem,
        }))
    }

    /// The first reading that shows the instance of `sandbox` at its
    /// member, or the last one of `FIRST_READING`, and how long it took.
    async fn first_reading(&self, route: &str, sandbox: &str) -> (Duration, &'static str) {
        let began = tokio::time::Instant::now();
        loop {
            let observed = self.supervision.controller().observed(route);
            let has = matches!(&observed, ObservedInstance::Reported(status) if status.sandbox_id == sandbox);
            if has || began.elapsed() >= FIRST_READING {
                return (began.elapsed(), reading(&observed, sandbox));
            }
            tokio::time::sleep(READING_POLL).await;
        }
    }

    /// What the watcher of the boot of `route` does now, by the launch of
    /// the current boot of the actor.
    fn watched(&self, actor: &str, route: &str, generation: &str) -> Poll {
        let launch = self.registry.launch(actor);
        let launch = launch.filter(|launch| {
            launch.route == route && launch.generation == generation && launch.failure.is_none()
        });
        match launch.map(|launch| launch.state) {
            Some(LaunchState::Launched) => Poll::Read,
            // A stop that fails while the actor runs makes the launch live
            // again.
            Some(LaunchState::Stopping) => Poll::Wait,
            _ => Poll::End,
        }
    }

    /// Reads the instance of a boot until the boot is over. An instance
    /// that ended, in two readings, or that no member hosts for
    /// `ABSENT_LIMIT`, is the failure of the sandbox. No reading counts
    /// while a stop of the boot is under way.
    async fn watch(
        self: Arc<Self>,
        actor: String,
        route: String,
        sandbox: String,
        generation: String,
    ) {
        let mut ended: Option<String> = None;
        let mut absent: Option<tokio::time::Instant> = None;
        loop {
            tokio::time::sleep(VERDICT_POLL).await;
            match self.watched(&actor, &route, &generation) {
                Poll::Read => {}
                Poll::Wait => {
                    (ended, absent) = (None, None);
                    continue;
                }
                Poll::End => return,
            }
            let supervision = self.supervision.supervision(&route, &sandbox);
            let gone = match supervision {
                InstanceSupervision::Unavailable => {
                    gone(&self.supervision.controller().observed(&route), &sandbox)
                }
                _ => Gone::Unknown,
            };
            let verdict = match gone {
                Gone::Ended(text) => {
                    absent = None;
                    let again = ended.as_deref() == Some(text.as_str());
                    ended = Some(text.clone());
                    again.then_some(text)
                }
                Gone::Absent => {
                    ended = None;
                    let since = *absent.get_or_insert_with(tokio::time::Instant::now);
                    (since.elapsed() >= ABSENT_LIMIT).then(|| NOT_HOSTED.to_string())
                }
                Gone::Unknown => {
                    (ended, absent) = (None, None);
                    None
                }
            };
            if verdict.is_some_and(|text| self.fail(&actor, &route, &generation, &text)) {
                return;
            }
        }
    }

    /// The instance of the boot failed with `text`. False when the driver
    /// did not keep it.
    fn fail(&self, actor: &str, route: &str, generation: &str, text: &str) -> bool {
        let failed = self.registry.change_launch(actor, |launch| {
            let watched = launch.route == route
                && launch.generation == generation
                && launch.state == LaunchState::Launched
                && launch.failure.is_none();
            watched.then(|| Launched {
                failure: Some(text.to_string()),
                ..launch.clone()
            })
        });
        match failed {
            Ok(Some(_)) => {
                tracing::warn!(sandbox = %actor, route = %route, text = %text, "supervisor verdict");
                self.notices
                    .event(actor, "Warning", VERDICT_REASON, text.to_string());
                true
            }
            // A later boot or a stop: the verdict is of no sandbox.
            Ok(None) => true,
            Err(err) => {
                tracing::warn!(actor, %err, "the driver did not keep the verdict of the supervisor");
                false
            }
        }
    }

    /// What the driver does with the launches of the registry when it
    /// starts. The pool did not answer for a launch that is `launching`,
    /// and no agent gets its manifest from this process: its boot is over.
    /// A launch that is `stopping` stays so: a stop of the gateway ends it,
    /// or makes it live again.
    pub fn recover(self: &Arc<Self>) {
        for (actor, launch) in self.registry.launches() {
            match launch.state {
                LaunchState::Launching => {
                    self.retire_route(&actor, &launch.route, "the driver started again");
                }
                LaunchState::Launched | LaunchState::Stopping if launch.failure.is_none() => {
                    tokio::spawn(self.clone().watch(
                        actor,
                        launch.route,
                        launch.sandbox_id,
                        launch.generation,
                    ));
                }
                _ => {}
            }
        }
    }

    /// Ends the launches whose boot Substrate ended with no call of the
    /// driver. `before` has the launches of the registry from before the
    /// list of `actors`: a boot that began after the list is not in it.
    pub fn reconcile(&self, before: &[(String, Launched)], actors: &[ateapi::Actor]) {
        let live = [LaunchState::Launched, LaunchState::Stopping];
        for (actor, launch) in before.iter().filter(|(_, l)| live.contains(&l.state)) {
            let listed = actors.iter().find(|listed| {
                let metadata = listed.metadata.as_ref();
                metadata.is_some_and(|metadata| metadata.name == *actor)
            });
            let Boot::Over(why) = boot(&launch.actor_uid, listed.map(uid_and_state)) else {
                continue;
            };
            match self
                .registry
                .move_launch(actor, &launch.route, &live, LaunchState::Retired)
            {
                Ok(Some(_)) => self.withdraw(&launch.route, why),
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(actor, %err, "the driver did not keep the end of a launch");
                }
            }
        }
    }

    /// Where the front sends a connection that names `route` and shows the
    /// client certificate with the hash `leaf_sha256`, or why it gets none.
    pub fn admit(&self, route: &str, leaf_sha256: &str) -> Result<Admitted, String> {
        // The sandbox names the route: it goes to the log as a route only.
        let named = if validate_route_handle(route).is_ok() {
            route
        } else {
            "(no route)"
        };
        let admitted = self.decide(route, leaf_sha256);
        match &admitted {
            Ok(admitted) => tracing::debug!(route = %named, owner = %admitted.owner, "admit"),
            Err(reason) => tracing::info!(route = %named, reason = %reason, "admit refused"),
        }
        admitted
    }

    fn decide(&self, route: &str, leaf_sha256: &str) -> Result<Admitted, String> {
        validate_route_handle(route).map_err(|_| "the route is no route handle")?;
        let (_, launch) = self
            .registry
            .by_route(route)
            .map_err(|Unreadable| "the driver cannot read its records")?
            .ok_or("unknown route")?;
        if launch.state != LaunchState::Launched {
            return Err(format!("the launch is {}", launch.state.name()));
        }
        if launch.leaf_sha256 != leaf_sha256 {
            return Err("another client certificate".to_string());
        }
        let view = self.supervision.controller().pool_view();
        let view = view.ok_or("the pool view is not loaded")?;
        if !view.desired.contains(route) {
            return Err("the route is not desired".to_string());
        }
        if view.expired.contains(route) {
            return Err("the route is expired".to_string());
        }
        let owner = view.owners.get(route).ok_or("the route has no owner")?;
        let member = view
            .members
            .iter()
            .find(|m| m.member_id == owner.member_id && m.process_id == owner.process_id)
            .ok_or("the owner is not a member")?;
        if member.leaving {
            return Err("the owner is leaving".to_string());
        }
        Ok(Admitted {
            address: member.runtime_address.clone(),
            epoch: owner.auth_epoch,
            owner: owner_tag(owner),
        })
    }

    /// What the driver says about each of `routes`. The route of a boot
    /// whose stop is under way is live with no owner: the front keeps its
    /// connections until the actor stopped. An error when the registry does
    /// not say what it holds: the driver then calls no route gone.
    pub fn terms(&self, routes: &[String]) -> Result<Terms, Unreadable> {
        let view = self.supervision.controller().pool_view();
        let mut terms = BTreeMap::new();
        for route in routes {
            let launch = self.registry.by_route(route)?;
            let term = match launch.map(|(_, launch)| launch.state) {
                Some(LaunchState::Launched) => {
                    let owner = view.as_ref().and_then(|view| view.owners.get(route));
                    Term::Live {
                        epoch: owner.map(|owner| owner.auth_epoch),
                        owner: owner.map(owner_tag),
                    }
                }
                Some(LaunchState::Stopping) => Term::Live {
                    epoch: None,
                    owner: None,
                },
                _ => Term::Gone,
            };
            terms.insert(route.clone(), term);
        }
        Ok(Terms {
            boot: self.boot.clone(),
            revision: self.revision.fetch_add(1, Ordering::Relaxed) + 1,
            routes: terms,
        })
    }
}

/// Why a launch has no manifest when its boot ended during the launch.
const OVER: &str = "the boot of the launch is over";

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use openshell_supervisor_control::proto::{SandboxInstanceAssignment, SandboxInstanceStatus};
    use openshell_supervisor_control::{
        ActivationRequest, InstancePlacement, MemberView, PlacementFuture, PlacementRequest,
        PoolView, PreparationRelease, PreparationRequest, PreparationRetirement,
        PreparationRevision, PreparedRuntime, SupervisorHostController,
    };
    use tokio_rustls::rustls::pki_types::CertificateDer;
    use tokio_rustls::rustls::pki_types::pem::PemObject;

    use super::*;
    use crate::leaf::tests::{ca, client_key, verify_client};
    use crate::plan::tests::launch_of;
    use crate::registry::tests::launched;
    use crate::watch::Notice;

    const MEMBER: &str = "member-1";
    const PROCESS: &str = "process-1";
    const ADDRESS: &str = "10.0.0.7:5500";

    type Hook = Box<dyn FnOnce() + Send>;

    /// The durable records of a pool with one member, which takes each
    /// launch.
    pub(crate) struct Placement {
        controller: SupervisorHostController,
        /// The pool refuses the next launch with this text.
        pub refuse: Mutex<Option<String>>,
        /// The member reports each instance that it gets, at once.
        pub reports: AtomicBool,
        /// What a test does while the pool places the next launch.
        pub hook: Mutex<Option<Hook>>,
        /// How long the pool takes to place a launch, in milliseconds.
        pub delay_ms: AtomicU64,
    }

    impl std::fmt::Debug for Placement {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Placement")
        }
    }

    fn unused<T: Send + 'static>() -> PlacementFuture<T> {
        Box::pin(async { Err("no test calls this".to_string()) })
    }

    fn status(
        route: &str,
        sandbox: &str,
        phase: SandboxInstancePhaseReport,
    ) -> SandboxInstanceStatus {
        SandboxInstanceStatusReport {
            route: route.to_string(),
            sandbox_id: sandbox.to_string(),
            ready: phase == SandboxInstancePhaseReport::Supervising,
            phase,
        }
        .to_proto()
    }

    impl InstancePlacement for Placement {
        fn place_launch(&self, request: PlacementRequest) -> PlacementFuture {
            if let Some(hook) = self.hook.lock().unwrap().take() {
                hook();
            }
            if let Some(refused) = self.refuse.lock().unwrap().take() {
                return Box::pin(async { Err(refused) });
            }
            let assignment = &request.assignment;
            let route = assignment.route.clone();
            let mut view = self.controller.pool_view().unwrap_or_default();
            if view.members.is_empty() {
                view.members.push(MemberView {
                    member_id: MEMBER.to_string(),
                    process_id: PROCESS.to_string(),
                    runtime_address: ADDRESS.to_string(),
                    leaving: false,
                });
            }
            let owner = InstanceOwner {
                member_id: MEMBER.to_string(),
                process_id: PROCESS.to_string(),
                auth_epoch: request.auth_epoch,
                supervisor_instance_id: None,
                takeover: None,
            };
            view.owners.insert(route.clone(), owner);
            view.desired.insert(route.clone());
            if self.reports.load(Ordering::Relaxed) {
                let starting = SandboxInstancePhaseReport::Starting;
                let status = status(&route, &assignment.sandbox_id, starting);
                view.reports.insert(route, status);
            }
            self.controller
                .update_pool(view, tokio::time::Instant::now());
            let delay = Duration::from_millis(self.delay_ms.load(Ordering::Relaxed));
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(())
            })
        }

        fn prepare_runtime(&self, _: PreparationRequest) -> PlacementFuture {
            unused()
        }

        fn prepared_runtimes(
            &self,
            _: String,
            _: Vec<String>,
        ) -> PlacementFuture<Vec<PreparedRuntime>> {
            unused()
        }

        fn release_preparation(
            &self,
            _: PreparationRevision,
        ) -> PlacementFuture<PreparationRelease> {
            unused()
        }

        fn retire_preparation(
            &self,
            _: PreparationRetirement,
        ) -> PlacementFuture<PreparationRelease> {
            unused()
        }

        fn activate_runtime(
            &self,
            _: ActivationRequest,
        ) -> PlacementFuture<SandboxInstanceAssignment> {
            unused()
        }

        fn recorded(&self) -> PlacementFuture<BTreeMap<String, i64>> {
            unused()
        }

        fn record_recovered(&self, _: SandboxInstanceAssignment) -> PlacementFuture {
            unused()
        }
    }

    /// A pool of the driver on the gateway's side of a supervisor pool
    /// with one member.
    pub(crate) struct Pooled {
        pub launches: Arc<Launches>,
        pub supervision: SharedSupervision,
        pub placement: Arc<Placement>,
        pub registry: Arc<Registry>,
        pub tickets: Arc<Tickets>,
        pub notices: Notices,
        /// The CA of the agents: its certificate and its key.
        pub agents_ca: (String, String),
        _dir: Option<tempfile::TempDir>,
    }

    /// With a registry in a directory of its own.
    pub(crate) fn pooled() -> Pooled {
        let dir = tempfile::tempdir().unwrap();
        let registry = Arc::new(Registry::open(dir.path().to_path_buf()).unwrap());
        Pooled {
            _dir: Some(dir),
            ..pooled_with(registry, Arc::default(), Notices::default())
        }
    }

    pub(crate) fn pooled_with(
        registry: Arc<Registry>,
        tickets: Arc<Tickets>,
        notices: Notices,
    ) -> Pooled {
        let supervision = SharedSupervision::new();
        let placement = Arc::new(Placement {
            controller: supervision.controller().clone(),
            refuse: Mutex::default(),
            reports: AtomicBool::new(true),
            hook: Mutex::default(),
            delay_ms: AtomicU64::new(0),
        });
        supervision
            .controller()
            .install_placement(placement.clone());
        let agents_ca = ca("agents");
        let launches = Launches::new(
            supervision.clone(),
            registry.clone(),
            tickets.clone(),
            notices.clone(),
            Issuer::new(&agents_ca.0, &agents_ca.1).unwrap(),
            Front {
                host: "front.test".to_string(),
                port: 8443,
                ca_pem: "the ca of the front".to_string(),
            },
        );
        Pooled {
            launches,
            supervision,
            placement,
            registry,
            tickets,
            notices,
            agents_ca,
            _dir: None,
        }
    }

    impl Launches {
        /// A stop of the boot that the registry has for `id`, after a read
        /// that shows the actor `uid`.
        pub(crate) fn stop(self: &Arc<Self>, id: &str, uid: &str) -> Stop {
            let read = actor(id, uid, ActorState::Running);
            self.stopping(id, &read, &self.seen(id)).unwrap().unwrap()
        }
    }

    impl Pooled {
        /// A start of the sandbox `id` in the actor of uid `u1`, and the
        /// launch of its boot, which asks with the key `tls_spki` for a
        /// workload in `/app`.
        pub(crate) async fn launch(&self, id: &str, tls_spki: &str) -> Result<Manifest, String> {
            self.registry.put(id, &format!("name-of-{id}")).unwrap();
            let launch = launch_of(id, "generation-1");
            let start = self.tickets.put(id, "u1", launch.clone(), || true).unwrap();
            start.arm();
            self.launches
                .launch(id, "u1", &launch, "/app", tls_spki)
                .await
        }

        /// The record of a launch of the sandbox `id` that the pool took.
        pub(crate) async fn launched(&self, id: &str) -> Launched {
            self.launch(id, &client_key().1).await.unwrap();
            self.registry.launch(id).unwrap()
        }

        /// The gateway lists the records of the pool again, and they are
        /// what `edit` makes of them.
        pub(crate) fn edit_view(&self, edit: impl FnOnce(&mut PoolView)) {
            let controller = self.supervision.controller();
            let mut view = controller.pool_view().unwrap_or_default();
            for assignment in controller.assignments() {
                let route = assignment.route.clone();
                view.assignments.entry(route).or_insert(assignment);
            }
            edit(&mut view);
            // After each launch of this process.
            let listed = tokio::time::Instant::now() + Duration::from_millis(1);
            controller.update_pool(view, listed);
        }

        /// The member reports the instance of `launch` in `phase`.
        pub(crate) fn report(&self, launch: &Launched, phase: SandboxInstancePhaseReport) {
            let status = status(&launch.route, &launch.sandbox_id, phase);
            self.edit_view(|view| {
                view.reports.insert(launch.route.clone(), status);
            });
        }

        pub(crate) fn withdrawn(&self, route: &str) -> bool {
            let withdrawals = self.supervision.controller().pool_withdrawals();
            withdrawals.iter().any(|withdrawn| withdrawn == route)
        }

        fn state(&self, id: &str) -> LaunchState {
            self.registry.launch(id).unwrap().state
        }

        fn failure(&self, id: &str) -> Option<String> {
            self.registry.launch(id).unwrap().failure
        }
    }

    /// The actor `name` as Substrate has it.
    pub(crate) fn actor(name: &str, uid: &str, state: ActorState) -> ateapi::Actor {
        ateapi::Actor {
            metadata: Some(ateapi::ResourceMetadata {
                name: name.to_string(),
                uid: uid.to_string(),
                ..Default::default()
            }),
            status: Some(ateapi::ActorStatus {
                state: state as i32,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn sha256_of_pem(certificate: &str) -> String {
        let der = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
        leaf::hex(&Sha256::digest(&der))
    }

    #[tokio::test]
    async fn a_launch_keeps_its_record_before_the_pool_gets_it_and_gives_the_manifest_with_the_relay()
     {
        let pooled = pooled();
        let (_, spki) = client_key();
        // What the registry has when the pool gets the registration.
        let at_placement = Arc::new(Mutex::new(None));
        *pooled.placement.hook.lock().unwrap() = Some(Box::new({
            let (registry, seen) = (pooled.registry.clone(), at_placement.clone());
            move || *seen.lock().unwrap() = registry.launch("s1")
        }));
        let manifest = pooled.launch("s1", &spki).await.unwrap();

        let relay = manifest.relay.clone().unwrap();
        assert_eq!(manifest.wait_listen, None);
        assert_eq!(
            (relay.listen, relay.host.as_str(), relay.port),
            (CONTROL_ADDRESS, "front.test", 8443)
        );
        assert_eq!(relay.ca_pem, "the ca of the front");
        // The certificate is one of the CA of the agents, for the key of
        // the question.
        verify_client(&pooled.agents_ca.0, &relay.cert_pem).unwrap();
        let der = CertificateDer::from_pem_slice(relay.cert_pem.as_bytes()).unwrap();
        let (_, certificate) = x509_parser::parse_x509_certificate(&der).unwrap();
        assert_eq!(leaf::hex(certificate.public_key().raw), spki);

        let record = pooled.registry.launch("s1").unwrap();
        let before = at_placement.lock().unwrap().clone().unwrap();
        assert_eq!(before.state, LaunchState::Launching);
        assert_eq!(
            record,
            Launched {
                state: LaunchState::Launched,
                ..before
            }
        );
        assert_eq!(record.leaf_sha256, sha256_of_pem(&relay.cert_pem));
        assert_eq!(
            (record.sandbox_id.as_str(), record.actor_uid.as_str()),
            ("s1", "u1")
        );
        assert_eq!(
            (record.tls_spki.as_str(), record.workdir.as_str()),
            (spki.as_str(), "/app")
        );
        assert_eq!(record.generation, manifest.generation);
        // The route of the record is the one that the sandbox names.
        assert!(manifest.files[0].data.contains(&record.route));
        assert!(!pooled.withdrawn(&record.route));
        // The pool has the registration with the directory of the workload.
        let assignment = pooled.supervision.controller().assignment(&record.route);
        let material = String::from_utf8(assignment.unwrap().launch_material).unwrap();
        assert!(material.contains(r#""workdir":"/app""#), "{material}");
        assert!(material.contains("gateway.token.value"));
    }

    #[tokio::test]
    async fn a_launch_that_the_pool_does_not_take_fails_with_the_cause_and_leaves_no_instance() {
        let pooled = pooled();
        *pooled.placement.refuse.lock().unwrap() = Some("no member has room".to_string());
        let (_, spki) = client_key();
        assert_eq!(
            pooled.launch("s1", &spki).await.unwrap_err(),
            "the supervisor pool did not take the sandbox: no member has room"
        );
        let record = pooled.registry.launch("s1").unwrap();
        assert_eq!(record.state, LaunchState::Retired);
        assert!(pooled.withdrawn(&record.route));

        // A gateway whose pool has no records yet.
        let dir = tempfile::tempdir().unwrap();
        let registry = Arc::new(Registry::open(dir.path().to_path_buf()).unwrap());
        let no_pool = Pooled {
            launches: Launches::new(
                SharedSupervision::new(),
                registry.clone(),
                pooled.tickets.clone(),
                Notices::default(),
                Issuer::new(&pooled.agents_ca.0, &pooled.agents_ca.1).unwrap(),
                pooled.launches.front.clone(),
            ),
            registry,
            tickets: pooled.tickets.clone(),
            ..self::pooled()
        };
        assert_eq!(
            no_pool.launch("s2", &spki).await.unwrap_err(),
            "the supervisor pool did not take the sandbox: the supervisor pool is not ready to place sandbox instances"
        );
        assert_eq!(no_pool.state("s2"), LaunchState::Retired);

        // A key that is no P-256 key gets no certificate and no record.
        let refused = pooled.launch("s3", "3059").await.unwrap_err();
        assert!(refused.contains("P-256"), "{refused}");
        assert_eq!(pooled.registry.launch("s3"), None);
    }

    #[tokio::test]
    async fn a_launch_that_comes_back_after_its_boot_withdraws_the_route_again() {
        let pooled = pooled();
        // The stop of the sandbox comes while the pool places the launch.
        let stopped = Arc::new(Mutex::new(None));
        *pooled.placement.hook.lock().unwrap() = Some(Box::new({
            let (launches, registry, stopped) = (
                pooled.launches.clone(),
                pooled.registry.clone(),
                stopped.clone(),
            );
            move || {
                launches.stop("s1", "u1").stopped("stop");
                *stopped.lock().unwrap() = registry.launch("s1");
            }
        }));
        let refused = pooled.launch("s1", &client_key().1).await.unwrap_err();
        assert_eq!(refused, OVER);
        let record = stopped.lock().unwrap().clone().unwrap();
        assert_eq!(record.state, LaunchState::Retired);
        assert_eq!(pooled.registry.launch("s1"), Some(record.clone()));
        // The pool took the launch after the withdrawal of the stop, and
        // forgot that one.
        let controller = pooled.supervision.controller();
        assert!(controller.assignment(&record.route).is_none());
        assert!(pooled.withdrawn(&record.route));
    }

    #[tokio::test]
    async fn a_launch_whose_start_ended_has_no_manifest_and_no_instance() {
        let pooled = pooled();
        // The delete of the sandbox comes while the pool places the launch.
        *pooled.placement.hook.lock().unwrap() = Some(Box::new({
            let tickets = pooled.tickets.clone();
            move || tickets.forget("s1")
        }));
        let refused = pooled.launch("s1", &client_key().1).await.unwrap_err();
        assert_eq!(refused, OVER);
        let record = pooled.registry.launch("s1").unwrap();
        assert_eq!(record.state, LaunchState::Retired);
        assert!(pooled.withdrawn(&record.route));
    }

    #[tokio::test]
    async fn a_later_launch_of_an_actor_withdraws_the_route_of_the_one_before() {
        let pooled = pooled();
        let first = pooled.launched("s1").await;
        let second = pooled.launched("s1").await;
        assert_ne!(first.route, second.route);
        assert!(pooled.withdrawn(&first.route));
        assert!(!pooled.withdrawn(&second.route));
        assert_eq!(pooled.registry.by_route(&first.route), Ok(None));
    }

    #[tokio::test]
    async fn a_launch_of_a_start_that_ended_changes_nothing_of_the_start_after_it() {
        let pooled = pooled();
        pooled.registry.put("s1", "name-of-s1").unwrap();
        let key = client_key().1;
        // The first start ended before the launch of its boot came.
        let first = launch_of("s1", "generation-1");
        drop(
            pooled
                .tickets
                .put("s1", "u1", first.clone(), || true)
                .unwrap(),
        );
        // The start after it has its ticket, and the pool took its launch.
        let second = launch_of("s1", "generation-2");
        let start = pooled
            .tickets
            .put("s1", "u1", second.clone(), || true)
            .unwrap();
        start.arm();
        let launched = pooled
            .launches
            .launch("s1", "u1", &second, "/app", &key)
            .await;
        launched.unwrap();
        let record = pooled.registry.launch("s1").unwrap();
        assert_eq!(
            (record.state, &record.route),
            (LaunchState::Launched, &second.route)
        );

        let late = pooled
            .launches
            .launch("s1", "u1", &first, "/app", &key)
            .await;
        assert_eq!(late.unwrap_err(), OVER);
        assert_eq!(pooled.registry.launch("s1"), Some(record.clone()));
        let controller = pooled.supervision.controller();
        assert!(controller.pool_withdrawals().is_empty());
        assert!(controller.assignment(&first.route).is_none());
        let admitted = pooled.launches.admit(&record.route, &record.leaf_sha256);
        assert!(admitted.is_ok(), "{admitted:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_manifest_waits_three_seconds_at_most_for_the_first_report_of_the_instance() {
        let pooled = pooled();
        let began = tokio::time::Instant::now();
        pooled.launched("s1").await;
        assert_eq!(began.elapsed(), Duration::ZERO);

        // A member that reports nothing: the manifest comes anyway.
        pooled.placement.reports.store(false, Ordering::Relaxed);
        let began = tokio::time::Instant::now();
        let launch = pooled.launched("s2").await;
        assert_eq!(began.elapsed(), FIRST_READING);
        assert_eq!(launch.state, LaunchState::Launched);
    }

    #[tokio::test]
    async fn the_front_gets_the_member_of_a_route_of_the_current_boot_only() {
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let admit = || pooled.launches.admit(&launch.route, &launch.leaf_sha256);
        let mut tag = Sha256::new();
        tag.update(b"member-1\0process-1");
        assert_eq!(
            admit(),
            Ok(Admitted {
                address: ADDRESS.to_string(),
                epoch: 1,
                owner: leaf::hex(&tag.finalize()[..8]),
            })
        );

        let refused = |route: &str, leaf: &str| pooled.launches.admit(route, leaf).unwrap_err();
        assert_eq!(
            refused("s1", &launch.leaf_sha256),
            "the route is no route handle"
        );
        assert_eq!(
            refused("rt-00000000000000000000000000000000", &launch.leaf_sha256),
            "unknown route"
        );
        assert_eq!(refused(&launch.route, "aa"), "another client certificate");
        assert_eq!(refused(&launch.route, ""), "another client certificate");
        // The certificate of another sandbox that runs.
        let other = pooled.launched("s2").await;
        for (route, leaf) in [
            (&launch.route, &other.leaf_sha256),
            (&other.route, &launch.leaf_sha256),
        ] {
            assert_eq!(refused(route, leaf), "another client certificate");
        }
        let admitted = pooled.launches.admit(&other.route, &other.leaf_sha256);
        assert!(admitted.is_ok(), "{admitted:?}");

        // What the pool says about the route.
        let view = pooled.supervision.controller().pool_view().unwrap();
        let route = launch.route.clone();
        type Edit = Box<dyn FnOnce(&mut PoolView)>;
        let edits: [(&str, Edit); 6] = [
            ("the route is not desired", {
                let route = route.clone();
                Box::new(move |view| {
                    view.desired.remove(&route);
                })
            }),
            ("the route is expired", {
                let route = route.clone();
                Box::new(move |view| {
                    view.expired.insert(route);
                })
            }),
            ("the route has no owner", {
                let route = route.clone();
                Box::new(move |view| {
                    view.owners.remove(&route);
                })
            }),
            (
                "the owner is not a member",
                Box::new(|view| view.members.clear()),
            ),
            (
                "the owner is not a member",
                Box::new(|view| view.members[0].process_id = "process-2".to_string()),
            ),
            (
                "the owner is leaving",
                Box::new(|view| view.members[0].leaving = true),
            ),
        ];
        for (reason, edit) in edits {
            pooled.edit_view(edit);
            assert_eq!(admit().unwrap_err(), reason);
            pooled.edit_view(|edited| *edited = view.clone());
            assert!(admit().is_ok(), "{reason}");
        }

        // The state of the launch.
        let registry = &pooled.registry;
        let to = |state| {
            let all = [
                LaunchState::Launching,
                LaunchState::Launched,
                LaunchState::Stopping,
                LaunchState::Retired,
            ];
            let moved = registry.move_launch("s1", &launch.route, &all, state);
            assert!(moved.unwrap().is_some());
        };
        for (state, reason) in [
            (LaunchState::Launching, "the launch is launching"),
            (LaunchState::Stopping, "the launch is stopping"),
            (LaunchState::Retired, "the launch is retired"),
        ] {
            to(state);
            assert_eq!(admit().unwrap_err(), reason);
        }
        to(LaunchState::Launched);
        assert!(admit().is_ok());

        // A gateway that did not list the records of its pool yet.
        let not_loaded = self::pooled();
        not_loaded.registry.put("s1", "alice").unwrap();
        not_loaded
            .registry
            .put_launch("s1", launch.clone())
            .unwrap();
        assert_eq!(
            not_loaded
                .launches
                .admit(&launch.route, &launch.leaf_sha256),
            Err("the pool view is not loaded".to_string())
        );

        registry.poison();
        assert_eq!(admit().unwrap_err(), "the driver cannot read its records");
    }

    #[tokio::test(start_paused = true)]
    async fn an_instance_that_ended_is_the_failure_of_the_sandbox_with_a_fixed_text() {
        let failed = |error: &str| SandboxInstancePhaseReport::Failed {
            error: error.to_string(),
        };
        for (phase, text) in [
            (
                failed("image workspace validation failed: /srv is the token abc"),
                WORKSPACE_VALIDATION_FAILED_MESSAGE.to_string(),
            ),
            (failed("the token abc"), SUPERVISOR_FAILED.to_string()),
            (
                SandboxInstancePhaseReport::Exited { exit_code: 3 },
                "the sandbox instance ended with exit code 3".to_string(),
            ),
        ] {
            let pooled = pooled();
            let mut notices = pooled.notices.subscribe();
            let launch = pooled.launched("s1").await;
            pooled.report(&launch, SandboxInstancePhaseReport::Supervising);
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert_eq!(pooled.failure("s1"), None);

            pooled.report(&launch, phase);
            tokio::time::sleep(VERDICT_POLL * 3).await;
            assert_eq!(pooled.failure("s1"), Some(text.clone()));
            assert_eq!(pooled.state("s1"), LaunchState::Launched);
            let Ok(Notice::Platform(of)) = notices.try_recv() else {
                panic!("a platform event");
            };
            let event = of.event.unwrap();
            assert_eq!(
                [&of.sandbox_id, &event.r#type, &event.reason, &event.message],
                ["s1", "Warning", VERDICT_REASON, &text]
            );
            // One time: the watcher of the boot ended.
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert!(notices.try_recv().is_err());
            // The failure stays with the record until the next launch.
            pooled.launches.stop("s1", "u1").stopped("stop");
            assert_eq!(pooled.failure("s1"), Some(text));
            assert_eq!(pooled.state("s1"), LaunchState::Retired);
            assert_eq!(pooled.launched("s1").await.failure, None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_reading_of_an_end_and_a_short_absence_are_no_failure() {
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let failed = SandboxInstancePhaseReport::Failed {
            error: "a reading".to_string(),
        };
        // One poll reads the end, and the next one does not.
        pooled.report(&launch, failed);
        tokio::time::sleep(VERDICT_POLL * 3 / 2).await;
        pooled.report(&launch, SandboxInstancePhaseReport::Supervising);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.failure("s1"), None);

        // The pool does not host the instance.
        pooled.edit_view(|view| {
            view.expired.insert(launch.route.clone());
        });
        tokio::time::sleep(ABSENT_LIMIT - VERDICT_POLL).await;
        assert_eq!(pooled.failure("s1"), None);
        // It hosts the instance again, and then no more.
        pooled.edit_view(|view| {
            view.expired.remove(&launch.route);
        });
        tokio::time::sleep(VERDICT_POLL * 2).await;
        pooled.edit_view(|view| {
            view.expired.insert(launch.route.clone());
        });
        tokio::time::sleep(ABSENT_LIMIT - VERDICT_POLL).await;
        assert_eq!(pooled.failure("s1"), None);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        assert_eq!(pooled.failure("s1"), Some(NOT_HOSTED.to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_an_instance_is_no_failure_of_a_boot_that_stops_or_of_a_later_boot() {
        let failed = || SandboxInstancePhaseReport::Failed {
            error: "ended".to_string(),
        };
        // The stop of the sandbox began, and the instance ends.
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let stop = pooled.launches.stop("s1", "u1");
        assert_eq!(pooled.state("s1"), LaunchState::Stopping);
        pooled.report(&launch, failed());
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.failure("s1"), None);
        // The actor stopped.
        stop.stopped("stop");
        assert_eq!(pooled.state("s1"), LaunchState::Retired);
        assert!(pooled.withdrawn(&launch.route));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.failure("s1"), None);

        // The instance of the boot before the current one ends.
        let first = pooled.launched("s2").await;
        let second = pooled.launched("s2").await;
        pooled.report(&first, failed());
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(pooled.registry.launch("s2"), Some(second));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_keeps_the_route_for_the_front_and_one_that_fails_makes_the_launch_live_again() {
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let admit = || pooled.launches.admit(&launch.route, &launch.leaf_sha256);
        let term = || {
            let terms = pooled.launches.terms(std::slice::from_ref(&launch.route));
            terms.unwrap().routes.remove(&launch.route).unwrap()
        };
        assert!(matches!(
            term(),
            Term::Live {
                epoch: Some(1),
                owner: Some(_)
            }
        ));

        // The front admits no new connection, and keeps the ones that the
        // sandbox has. The pool has the instance still.
        let stop = pooled.launches.stop("s1", "u1");
        assert_eq!(admit().unwrap_err(), "the launch is stopping");
        assert_eq!(
            term(),
            Term::Live {
                epoch: None,
                owner: None
            }
        );
        assert!(!pooled.withdrawn(&launch.route));

        // The suspend of the actor failed, and the actor runs: the launch
        // is as it was before.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let runs = actor("s1", "u1", ActorState::Running);
        stop.failed(Ok(&runs), "the suspend failed");
        assert_eq!(pooled.registry.launch("s1"), Some(launch.clone()));
        assert!(admit().is_ok());
        assert!(matches!(
            term(),
            Term::Live {
                epoch: Some(1),
                owner: Some(_)
            }
        ));
        assert!(!pooled.withdrawn(&launch.route));
        // The watcher of the boot reads again.
        let failed = SandboxInstancePhaseReport::Failed {
            error: "ended".to_string(),
        };
        pooled.report(&launch, failed);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        assert_eq!(pooled.failure("s1"), Some(SUPERVISOR_FAILED.to_string()));

        // A stop of a boot that is over changes nothing at its end.
        let stop = pooled.launches.stop("s1", "u1");
        pooled.launches.retire("s1", "delete");
        stop.failed(Ok(&runs), "the suspend failed");
        assert_eq!(pooled.state("s1"), LaunchState::Retired);
        assert_eq!(term(), Term::Gone);
        // The next stop has no launch: it is one of the actor of its read.
        let stop = pooled.launches.stop("s1", "u2");
        assert!(!stop.has_launch());
        assert_eq!(stop.actor_uid(), "u2");
    }

    #[tokio::test]
    async fn a_stop_that_ends_with_no_result_leaves_the_launch_stopping() {
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let stopping = Launched {
            state: LaunchState::Stopping,
            ..launch.clone()
        };
        // The gateway gave the stop up: nothing says what the actor is.
        drop(pooled.launches.stop("s1", "u1"));
        assert_eq!(pooled.registry.launch("s1"), Some(stopping));
        let admitted = pooled.launches.admit(&launch.route, &launch.leaf_sha256);
        assert_eq!(admitted.unwrap_err(), "the launch is stopping");
        assert!(!pooled.withdrawn(&launch.route));

        // The next stop of the sandbox is one of the same launch, and of
        // its actor.
        let stop = pooled.launches.stop("s1", "u2");
        assert!(stop.has_launch());
        assert_eq!(stop.actor_uid(), "u1");
        stop.stopped("stop");
        assert_eq!(pooled.state("s1"), LaunchState::Retired);
        assert!(pooled.withdrawn(&launch.route));
    }

    #[tokio::test]
    async fn the_read_after_a_failed_stop_says_what_the_launch_is() {
        use LaunchState::{Launched as Live, Retired, Stopping};
        let read = |uid: &str, state| Ok(actor("s1", uid, state));
        let rows: [(Result<ateapi::Actor, Status>, LaunchState); 7] = [
            (read("u1", ActorState::Running), Live),
            (read("u1", ActorState::Suspended), Retired),
            (read("u1", ActorState::Crashed), Retired),
            (read("u2", ActorState::Running), Retired),
            (Err(Status::not_found("Actor s1 not found")), Retired),
            (read("u1", ActorState::Suspending), Stopping),
            (Err(Status::unavailable("no connection")), Stopping),
        ];
        for (read, after) in rows {
            let pooled = pooled();
            let launch = pooled.launched("s1").await;
            let stop = pooled.launches.stop("s1", "u1");
            stop.failed(read.as_ref(), "the suspend failed");
            let record = Launched {
                state: after,
                ..launch.clone()
            };
            assert_eq!(pooled.registry.launch("s1"), Some(record), "{read:?}");
            assert_eq!(
                pooled.withdrawn(&launch.route),
                after == Retired,
                "{read:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_stop_that_ended_retires_its_own_route_and_no_later_launch_of_the_name() {
        let pooled = pooled();
        let first = pooled.launched("s1").await;
        let stop = pooled.launches.stop("s1", "u1");
        // The name has a later launch when the stop ends.
        let second = pooled.launched("s1").await;
        stop.stopped("stop");
        assert_eq!(pooled.registry.launch("s1"), Some(second.clone()));
        assert!(pooled.withdrawn(&first.route) && !pooled.withdrawn(&second.route));
        let admitted = pooled.launches.admit(&second.route, &second.leaf_sha256);
        assert!(admitted.is_ok(), "{admitted:?}");
    }

    #[test]
    fn a_call_acts_on_the_boot_that_it_saw_before_its_read_and_on_no_other() {
        use ActorState::{Crashed, Resuming, Running, Suspended};
        use LaunchState::{Launched as Live, Retired, Stopping};
        let none = Seen(None);
        let live = Seen(Some(("r1".to_string(), true)));
        let over = Seen(Some(("r1".to_string(), false)));
        let now = |route: &str, state| {
            Some(Launched {
                state,
                ..launched("s1", route)
            })
        };
        // What the call saw, the launch now, the uid and the state of the
        // read, and what the boot is.
        let rows = [
            (&none, None, "u1", Running, Since::Same),
            (&none, now("r1", Live), "u1", Running, Since::Changed),
            (&live, None, "u1", Running, Since::Changed),
            (&over, None, "u1", Suspended, Since::Changed),
            (&live, now("r1", Stopping), "u1", Running, Since::Same),
            (&live, now("r1", Live), "u2", Running, Since::Same),
            (&over, now("r1", Retired), "u2", Running, Since::Same),
            (&over, now("r1", Retired), "u1", Suspended, Since::Same),
            (&live, now("r2", Live), "u1", Running, Since::Changed),
            // A launch began and ended.
            (&over, now("r2", Retired), "u1", Suspended, Since::Changed),
            // The launch that the call saw ended.
            (&live, now("r1", Retired), "u1", Suspended, Since::Over),
            (&live, now("r1", Retired), "u1", Crashed, Since::Over),
            (&live, now("r1", Retired), "u1", Running, Since::Changed),
            (&live, now("r1", Retired), "u1", Resuming, Since::Changed),
            (&live, now("r1", Retired), "u2", Suspended, Since::Changed),
            (&live, now("r1", Retired), "u2", Crashed, Since::Changed),
        ];
        for (seen, now, uid, state, since) in rows {
            let read = actor("s1", uid, state);
            let is = seen.since(now.as_ref(), &read);
            assert_eq!(is, since, "{seen:?} {now:?} {uid} {state:?}");
        }
    }

    #[tokio::test]
    async fn a_stop_of_a_boot_that_is_over_has_no_launch_and_changes_no_record() {
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        // What a call saw before the end of the boot, and after it.
        let before = pooled.launches.seen("s1");
        pooled.launches.retire("s1", "the actor is suspended");
        let after = pooled.launches.seen("s1");
        let retired = pooled.registry.launch("s1");
        let read = actor("s1", &launch.actor_uid, ActorState::Suspended);
        for seen in [before, after] {
            let stop = pooled
                .launches
                .stopping("s1", &read, &seen)
                .unwrap()
                .unwrap();
            assert!(!stop.has_launch(), "{seen:?}");
            stop.stopped("stop");
            assert_eq!(pooled.registry.launch("s1"), retired, "{seen:?}");
        }
    }

    #[tokio::test]
    async fn a_stop_gets_nothing_when_the_record_of_the_launch_that_it_saw_is_gone() {
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let seen = pooled.launches.seen("s1");
        // A delete of the sandbox.
        pooled.registry.remove("s1").unwrap();
        let read = actor("s1", &launch.actor_uid, ActorState::Running);
        assert!(
            pooled
                .launches
                .stopping("s1", &read, &seen)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_driver_that_starts_again_ends_a_launch_with_no_answer_and_watches_the_others() {
        let pooled = pooled();
        let registry = &pooled.registry;
        let record = |id: &str, route: &str, state| {
            registry.put(id, id).unwrap();
            let launch = Launched {
                state,
                ..launched(id, route)
            };
            registry.put_launch(id, launch.clone()).unwrap();
            launch
        };
        let asked = record("s1", "rt-0000000000000001", LaunchState::Launching);
        let live = record("s2", "rt-0000000000000002", LaunchState::Launched);
        let stops = record("s3", "rt-0000000000000003", LaunchState::Stopping);
        pooled.launches.recover();
        assert_eq!(pooled.state("s1"), LaunchState::Retired);
        assert!(pooled.withdrawn(&asked.route));
        assert_eq!(registry.launch("s2"), Some(live.clone()));
        assert_eq!(registry.launch("s3"), Some(stops.clone()));
        assert!(!pooled.withdrawn(&live.route) && !pooled.withdrawn(&stops.route));

        // The instance of a boot ends.
        let ends = |launch: &Launched| {
            pooled.edit_view(|view| {
                let owner = InstanceOwner {
                    member_id: MEMBER.to_string(),
                    process_id: PROCESS.to_string(),
                    auth_epoch: 1,
                    supervisor_instance_id: None,
                    takeover: None,
                };
                view.owners.insert(launch.route.clone(), owner);
            });
            let failed = SandboxInstancePhaseReport::Failed {
                error: "ended".to_string(),
            };
            pooled.report(launch, failed);
        };
        // The one of the live boot: its watcher reads it.
        ends(&live);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        assert_eq!(pooled.failure("s2"), Some(SUPERVISOR_FAILED.to_string()));

        // The one of the boot that stops is no failure. A stop of that boot
        // then fails while its actor runs, and its watcher reads again.
        ends(&stops);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        assert_eq!(pooled.failure("s3"), None);
        let stop = pooled.launches.stop("s3", "u1");
        let runs = actor("s3", "u1", ActorState::Running);
        stop.failed(Ok(&runs), "the suspend failed");
        assert_eq!(pooled.state("s3"), LaunchState::Launched);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        assert_eq!(pooled.failure("s3"), Some(SUPERVISOR_FAILED.to_string()));
    }

    #[tokio::test]
    async fn a_boot_that_substrate_ended_has_no_route_after_the_next_list() {
        let pooled = pooled();
        let registry = &pooled.registry;
        let record = |id: &str, state| {
            registry.put(id, id).unwrap();
            let route = format!("rt-00000000000000{id}");
            let launch = Launched {
                state,
                ..launched(id, &route)
            };
            registry.put_launch(id, launch).unwrap();
        };
        use LaunchState::{Launched as Live, Launching, Retired, Stopping};
        // The sandbox, the state of its launch, its actor, and the state
        // of the launch after the list.
        let rows = [
            ("s1", Live, Some(("u1", ActorState::Suspended)), Retired),
            ("s2", Live, Some(("u1", ActorState::Running)), Live),
            ("s3", Live, None, Retired),
            ("s4", Live, Some(("u2", ActorState::Running)), Retired),
            (
                "s5",
                Launching,
                Some(("u1", ActorState::Suspended)),
                Launching,
            ),
            ("s6", Stopping, Some(("u1", ActorState::Crashed)), Retired),
            ("s7", Live, Some(("u1", ActorState::Suspending)), Live),
            ("s8", Live, Some(("u1", ActorState::Resuming)), Live),
        ];
        for (id, state, _, _) in rows {
            record(id, state);
        }
        let before = registry.launches();
        // A boot that began after the driver read its launches.
        record("s9", Live);
        let mut actors: Vec<ateapi::Actor> = rows
            .iter()
            .filter_map(|(id, _, listed, _)| listed.map(|(uid, state)| actor(id, uid, state)))
            .collect();
        actors.push(actor("s9", "u1", ActorState::Suspended));
        pooled.launches.reconcile(&before, &actors);
        for (id, _, _, after) in rows {
            let launch = registry.launch(id).unwrap();
            assert_eq!(launch.state, after, "{id}");
            assert_eq!(pooled.withdrawn(&launch.route), after == Retired, "{id}");
        }
        assert_eq!(pooled.state("s9"), Live);
    }
}
