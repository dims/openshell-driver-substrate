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

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use openshell_supervisor_control::{LaunchError, ObservedInstance, SharedSupervision};
use tonic::{Code, Status};
use wire::{Manifest, Relay};

use crate::ateapi::{self, ActorState};
use crate::layout::CONTROL_ADDRESS;
use crate::leaf::{self, Issuer};
use crate::order::Order;
use crate::plan::Launch;
use crate::registry::{LaunchState, Launched, Registry};
use crate::supervision::reading;
use crate::tickets::Tickets;
use crate::watch::Notices;

/// After the pool took a launch, the reply to the agent waits this long
/// for the first report of the instance from its member: the sandbox dials
/// the member right after the reply.
const FIRST_READING: Duration = Duration::from_secs(3);
const READING_POLL: Duration = Duration::from_millis(50);

/// The front of the supervisor pool, as the relay of an agent reaches it.
#[derive(Clone, Debug)]
pub struct Front {
    pub host: String,
    pub port: u16,
    /// The relay's TLS trust roots in PEM, from `relay.front_ca_file`.
    pub ca_pem: String,
}

pub struct Launches {
    pub(crate) supervision: SharedSupervision,
    pub(crate) registry: Arc<Registry>,
    pub(crate) tickets: Arc<Tickets>,
    pub(crate) notices: Notices,
    /// The turn of each call that changes an actor.
    pub(crate) order: Order,
    issuer: Issuer,
    front: Front,
    pub(crate) boot: String,
    pub(crate) revision: AtomicU64,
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
/// The call has its turn of the actor (`order`) from before it takes this
/// to its end: no other call of the order and no `reconcile` changes the
/// boot of the actor meanwhile. A launch that comes back after its start
/// ended takes no turn: `Launches::launch` then retires its own route
/// only.
///
/// Limits:
/// - The check and the call that follows it are two steps. A suspend and
///   a revert name the version of the read, so Substrate refuses one for
///   an actor that changed in between. A resume names the uid only, and
///   reaches an actor that changed.
/// - A question of an agent says which actor asks, and not which boot of
///   it: each one counts as one of the boot of the start that holds the
///   ticket. A start arms its ticket before ResumeActor, so a question of
///   an earlier boot that comes then takes the ticket, and `Launches::launch`
///   writes a `launching` record before the guest of the new boot exists.
/// - A stop that finds the launch `launching` leaves no mark. The start of
///   that launch ended, so the end of `Launches::launch` retires it.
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
            order: Order::default(),
            issuer,
            front,
            boot: leaf::hex(&leaf::random::<8>()),
            revision: AtomicU64::new(0),
        })
    }

    /// `FAILED_PRECONDITION` while the CA of the agents signs no
    /// certificate (`Issuer::check`): the agent of a boot would get no
    /// launch.
    pub fn can_launch(&self) -> Result<(), Status> {
        self.issuer.check().map_err(Status::failed_precondition)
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
    /// agent. The workload starts in `workdir`, and `key` is the key that
    /// the relay of the agent dials the front with. The record of the
    /// launch is on the disk before the pool gets the registration. A
    /// launch whose start ended changes no record and gives `OVER`.
    pub async fn launch(
        self: &Arc<Self>,
        actor: &str,
        uid: &str,
        launch: &Launch,
        workdir: &str,
        key: &leaf::ClientKey,
    ) -> Result<Manifest, String> {
        let leaf = self
            .issuer
            .sign(key)
            .map_err(|e| format!("the driver signed no client certificate: {e}"))?;
        let (route, sandbox) = (launch.route.as_str(), launch.sandbox_id.as_str());
        let record = Launched {
            sandbox_id: sandbox.to_string(),
            actor_uid: uid.to_string(),
            generation: launch.generation.clone(),
            route: route.to_string(),
            leaf_sha256: leaf.sha256,
            tls_spki: key.tls_spki(),
            workdir: workdir.to_string(),
            state: LaunchState::Launching,
            activation_uid: None,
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

    /// What the driver does with the launches of the registry when it
    /// starts. The pool did not answer for a launch that is `launching`,
    /// and no agent gets its manifest from this process: its boot is over.
    /// A launch that is `stopping` stays so: a stop of the gateway ends it,
    /// or makes it live again.
    pub fn recover(self: &Arc<Self>) {
        for (actor, launch) in self.registry.launches() {
            let view = self.registry.view(&actor);
            let failed = view.cause(&launch.actor_uid).is_some();
            match launch.state {
                LaunchState::Launching => {
                    self.retire_route(&actor, &launch.route, "the driver started again");
                }
                LaunchState::Launched | LaunchState::Stopping if !failed => {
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
    ///
    /// The launch of an actor whose call has its turn stays for this pass,
    /// and nothing does the pass again for that actor. Only a later list
    /// that shows the end of the boot still ends the launch. A launch
    /// stays for good when no later list shows it: for example an actor
    /// that was suspended at this list and runs again, with the same uid,
    /// at each later one.
    ///
    /// Only the poll of a watch stream runs this. So it runs only while a
    /// watch stream is polled, and a subscriber that does not read stalls
    /// it: a full channel blocks the next poll.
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
            let Some(_turn) = self.order.try_take(actor) else {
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
}

/// Why a launch has no manifest when its boot ended during the launch.
const OVER: &str = "the boot of the launch is over";

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use openshell_supervisor_control::{InstanceOwner, PoolView, SandboxInstancePhaseReport};
    use sha2::{Digest, Sha256};
    use tokio_rustls::rustls::pki_types::CertificateDer;
    use tokio_rustls::rustls::pki_types::pem::PemObject;

    use super::*;
    use crate::frontapi::Term;
    use crate::leaf::tests::{ca, client_key, verify_client};
    use crate::plan::tests::launch_of;
    use crate::registry::tests::launched;
    use crate::registry::{Failed, View};
    use crate::supervision::SUPERVISOR_FAILED;
    use crate::supervision::testing::{MEMBER, PROCESS, Placement, status};
    use crate::verdict::VERDICT_POLL;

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
        let now = std::time::SystemTime::now;
        pooled_of(registry, tickets, notices, ca("agents"), now)
    }

    /// With `agents_ca` as the CA of the agents, and `now` as its clock.
    pub(crate) fn pooled_of(
        registry: Arc<Registry>,
        tickets: Arc<Tickets>,
        notices: Notices,
        agents_ca: (String, String),
        now: impl Fn() -> std::time::SystemTime + Send + Sync + 'static,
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
        let launches = Launches::new(
            supervision.clone(),
            registry.clone(),
            tickets.clone(),
            notices.clone(),
            Issuer::new_with_clock(&agents_ca.0, &agents_ca.1, now).unwrap(),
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
            let key = leaf::spki_der(tls_spki).unwrap();
            self.launches.launch(id, "u1", &launch, "/app", &key).await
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

        pub(crate) fn state(&self, id: &str) -> LaunchState {
            self.registry.launch(id).unwrap().state
        }

        /// Why the sandbox `id` failed, for the actor of its launch.
        pub(crate) fn failure(&self, id: &str) -> Option<String> {
            let view = self.registry.view(id);
            let uid = &view.launch.as_ref().unwrap().actor_uid;
            view.cause(uid).map(|failed| failed.text.clone())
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

        let relay = &manifest.relay;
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
    }

    #[tokio::test(start_paused = true)]
    async fn a_launch_that_comes_back_after_its_boot_withdraws_the_route_again() {
        let pooled = pooled();
        // No first report of the instance would come.
        pooled.placement.reports.store(false, Ordering::Relaxed);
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
        let began = tokio::time::Instant::now();
        let refused = pooled.launch("s1", &client_key().1).await.unwrap_err();
        assert_eq!(refused, OVER);
        assert_eq!(began.elapsed(), Duration::ZERO);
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
        let key = leaf::spki_der(&client_key().1).unwrap();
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
        // The first boot of s4 failed, and the boot of its next start runs.
        let first = record("s4", "rt-0000000000000004", LaunchState::Launched);
        let cause = Failed::of(&first, "ended".to_string());
        let fails = |view: &View| {
            Some(View {
                failed: Some(cause),
                ..view.clone()
            })
        };
        registry.change("s4", fails).unwrap();
        let next = record("s4", "rt-0000000000000005", LaunchState::Launched);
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

        // The one of the boot beside the cause that its start superseded:
        // its watcher reads it too.
        ends(&next);
        tokio::time::sleep(VERDICT_POLL * 3).await;
        assert_eq!(pooled.failure("s4"), Some(SUPERVISOR_FAILED.to_string()));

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
            // A call of the sandbox has its turn.
            ("s0", Live, Some(("u1", ActorState::Suspended)), Live),
        ];
        for (id, state, _, _) in rows {
            record(id, state);
        }
        let turn = pooled.launches.order.try_take("s0").unwrap();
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

        // The next list, after that call.
        drop(turn);
        pooled.launches.reconcile(&before, &actors);
        let launch = registry.launch("s0").unwrap();
        assert_eq!(launch.state, Retired);
        assert!(pooled.withdrawn(&launch.route));
    }
}
