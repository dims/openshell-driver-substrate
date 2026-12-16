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

use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use openshell_supervisor_control::{LaunchError, ObservedInstance, SharedSupervision};
use tonic::{Code, Status};
use wire::{Manifest, Relay};

use crate::ateapi::{self, ActorState};
use crate::layout::CONTROL_ADDRESS;
use crate::leaf::{self, Issuer};
use crate::lifecycle::{self, Step};
use crate::order::{Order, Turn};
use crate::plan::{Launch, gateway_generation};
use crate::registry::{ExplicitStop, Failed, LaunchState, Launched, Owed, Registry, Target, View};
use crate::substrate::ActorWriter;
use crate::supervision::reading;
use crate::tickets::Tickets;
use crate::verdict::{REPAIR_LIMIT, REPAIR_WAIT, of_boot, owed};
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

/// Substrate's control API, for the actors of `atespace`.
pub struct Control {
    pub client: Arc<dyn ActorWriter>,
    pub atespace: String,
}

pub struct Launches {
    pub(crate) supervision: SharedSupervision,
    pub(crate) registry: Arc<Registry>,
    pub(crate) tickets: Arc<Tickets>,
    pub(crate) notices: Notices,
    /// The turn of each call that changes an actor.
    order: Order,
    issuer: Issuer,
    front: Front,
    pub(crate) control: Control,
    pub(crate) boot: String,
    pub(crate) revision: AtomicU64,
    /// The actors whose launch the driver found `launching` when it
    /// started, while the registry did not take the write that ends that
    /// launch (`end_resume`).
    unwritten: Mutex<HashSet<String>>,
}

/// Why the boot of a launch is over after a read that shows its actor
/// CRASHED.
const CRASHED: &str = "the actor crashed";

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
        Some((_, ActorState::Crashed)) => Boot::Over(CRASHED),
        Some((_, ActorState::Running)) => Boot::Runs,
        Some((_, state)) => Boot::Unsettled(state),
    }
}

/// What a read of the actor says for a resume that a restart of the
/// driver cut.
enum Cut {
    /// The actor is not RESUMING, gone, or a later one of the name, and
    /// why: no call.
    Over(&'static str),
    /// `ResumeActor`, with this version.
    Resume(i64),
    /// The read proves nothing: no call.
    Unknown,
}

/// `Cut` for the resume of the actor `uid` and `read`, a read of the
/// actor. Nothing for a name with no actor. A read with no uid, with no
/// state or with no version proves nothing: a call with no version has no
/// guard, and an actor that went from RESUMING to SUSPENDED after the read
/// would get a boot.
fn cut_of(uid: &str, read: Option<&ateapi::Actor>) -> Cut {
    let listed = read.map(uid_and_state);
    if listed.is_some_and(|(listed, _)| listed.is_empty()) {
        return Cut::Unknown;
    }
    let metadata = read.and_then(|read| read.metadata.as_ref());
    let version = metadata.map_or(0, |metadata| metadata.version);
    match boot(uid, listed) {
        Boot::Over(why) => Cut::Over(why),
        Boot::Runs => Cut::Over("the actor runs"),
        Boot::Unsettled(ActorState::Resuming) if version > 0 => Cut::Resume(version),
        Boot::Unsettled(ActorState::Resuming | ActorState::Unspecified) => Cut::Unknown,
        Boot::Unsettled(_) => Cut::Over("the actor is not RESUMING"),
    }
}

/// `launch` is the launch of the boot of `boot`.
fn same_boot(launch: &Launched, boot: &Launched) -> bool {
    launch.actor_uid == boot.actor_uid
        && launch.route == boot.route
        && launch.generation == boot.generation
}

pub(crate) fn uid_and_state(actor: &ateapi::Actor) -> (&str, ActorState) {
    let uid = actor.metadata.as_ref().map_or("", |m| m.uid.as_str());
    let state = actor.status.as_ref().map(|s| s.state());
    (uid, state.unwrap_or_default())
}

/// The activation of the boot of `actor`, when its worker assignment names
/// one.
pub(crate) fn activation(actor: &ateapi::Actor) -> Option<&str> {
    let status = actor.status.as_ref();
    let worker = status.and_then(|status| status.worker_assignment.as_ref());
    worker
        .map(|worker| worker.actor_activation_uid.as_str())
        .filter(|activation| !activation.is_empty())
}

/// The target of a new mark of the actor `uid` in `view`: the activation of
/// the cause of the actor, else the one of its launch that is `launched` or
/// `stopping`. With neither, the first read of the stop that names an
/// activation gives the target.
fn target(view: &View, uid: &str) -> Target {
    let bound = [LaunchState::Launched, LaunchState::Stopping];
    let launch = view.launch.as_ref();
    let launch = launch.filter(|launch| launch.actor_uid == uid && bound.contains(&launch.state));
    let of_cause = view.cause(uid).and_then(|cause| cause.activation.clone());
    let of_launch = launch.and_then(|launch| launch.activation_uid.clone());
    of_cause
        .or(of_launch)
        .map_or(Target::Unpinned, Target::Boot)
}

/// The target that a read of the actor `uid` is compared with: the one of
/// its pending stop, else the one that a new mark would have (`target`).
/// Nothing for an entry with another stop: a confirmed one, or one of
/// another actor.
fn aimed(view: &View, uid: &str) -> Option<Target> {
    match &view.stop {
        Some(stop) if stop.confirmed || stop.actor_uid != uid => None,
        Some(stop) => Some(stop.target.clone()),
        None => Some(target(view, uid)),
    }
}

/// `view` with the pending mark of an explicit stop of the actor `uid`,
/// and nothing for a view that stays as it is: a pending mark stays with
/// its target, and a confirmed one stays unless `boot` says that a read
/// shows a boot of the actor after it. The cause that the confirmed mark
/// acknowledged goes with it. Its target is `target`. A revert that the
/// driver owes for the cause goes for good.
///
/// An entry with no launch keeps the uid of the mark: no other record of
/// it names the actor when the mark goes.
fn marked(view: &View, uid: &str, boot: bool) -> Option<View> {
    let confirmed = view.stop.as_ref().map(|stop| stop.confirmed);
    if confirmed == Some(false) || (confirmed == Some(true) && !boot) {
        return None;
    }
    let acknowledged = confirmed.and(view.kept_cause(uid)).is_some();
    let kept = view.failed.clone().filter(|_| !acknowledged);
    let marked = View {
        failed: kept.map(|failed| Failed {
            owes: failed.owes.filter(|owes| *owes != Owed::Revert),
            ..failed
        }),
        stop: None,
        ..view.clone()
    };
    Some(View {
        stop: Some(ExplicitStop {
            actor_uid: uid.to_string(),
            target: target(&marked, uid),
            confirmed: false,
        }),
        actor_uid: marked.launch.is_none().then(|| uid.to_string()),
        ..marked
    })
}

/// The launch of the actor `uid` in a state of `from`, as `retired`.
fn over(launch: Option<&Launched>, uid: &str, from: &[LaunchState]) -> Option<Launched> {
    let launch = launch.filter(|launch| launch.actor_uid == uid && from.contains(&launch.state))?;
    Some(Launched {
        state: LaunchState::Retired,
        ..launch.clone()
    })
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
/// - A stop that finds the launch `launching` leaves it so. The start of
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
/// says what became of the actor, and for an explicit stop `confirmed`,
/// `fenced` or `refused` does too. A stop that ends with none of them
/// changes no record: a launch that is `stopping` stays so.
#[must_use]
pub struct Stop {
    launches: Arc<Launches>,
    actor: String,
    /// The uid of the actor that the stop ends.
    uid: String,
    /// The launch of the boot: `stopping`, or `launching` when the pool
    /// did not answer for it yet.
    launch: Option<Launched>,
    /// The stop is one of the gateway, with a mark in the registry.
    explicit: bool,
    /// `Launches::seen` from before the first read of the stop. When the
    /// boot ended at the first write of the stop or before it, the route
    /// of that boot, not live.
    seen: Seen,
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

    /// The stop is one of the gateway.
    pub fn explicit(&self) -> bool {
        self.explicit
    }

    /// The actor stopped: the boot is over, and the pool stops its
    /// instance. A later launch of the name stays as it is.
    pub fn stopped(mut self, why: &str) {
        if let Some(launch) = self.launch.take() {
            self.launches.retire_route(&self.actor, &launch.route, why);
        }
    }

    /// The launch of the actor as the stop left it, for a later read of the
    /// stop (`Seen::since`).
    pub(crate) fn seen(&self) -> &Seen {
        &self.seen
    }

    /// What the explicit stop of the actor does after `read`, a read of
    /// this call (`lifecycle::stop`). The mark of the stop has the target
    /// of that step before this returns a call: the activation that the
    /// read names for a stop with none, or the revert. A call names the
    /// version of its read, so a read with no version aims no call:
    /// `Step::Wait`, and the target stays.
    ///
    /// A read that shows the actor crashed proves its boot over. The same
    /// write ends the launch of the actor that is `launched` or `stopping`,
    /// and the pool stops its instance after it.
    pub(crate) fn aim(&mut self, read: &ateapi::Actor) -> std::io::Result<Step> {
        let state = uid_and_state(read).1;
        let version = read
            .metadata
            .as_ref()
            .map_or(0, |metadata| metadata.version);
        let from = [LaunchState::Launched, LaunchState::Stopping];
        let (mut step, mut ended) = (None, None);
        self.launches.registry.change(&self.actor, |view| {
            let stop = view.stop_of(&self.uid)?;
            let (target, next) = lifecycle::stop(&stop.target, state, activation(read));
            let waits = matches!(next, Step::Call(_)) && version <= 0;
            step = Some(if waits { Step::Wait } else { next });
            let crashed = state == ActorState::Crashed;
            let over = over(view.launch.as_ref(), &self.uid, &from).filter(|_| crashed);
            ended = over.as_ref().map(|launch| launch.route.clone());
            let aimed = View {
                launch: over.or_else(|| view.launch.clone()),
                stop: Some(ExplicitStop {
                    target: if waits { stop.target.clone() } else { target },
                    ..stop.clone()
                }),
                ..view.clone()
            };
            (aimed != *view).then_some(aimed)
        })?;
        if let Some(route) = ended {
            self.launch = None;
            self.launches.withdraw(&route, CRASHED);
        }
        step.ok_or_else(|| std::io::Error::other("the stop has no mark"))
    }

    /// The actor stopped: a call of the stop returned Ok, or a read shows
    /// the actor suspended. One write confirms the explicit stop, which
    /// then acknowledges the cause of the actor, and ends the boot and the
    /// call that the driver owes for the cause. The pool stops the
    /// instance of the boot after it. An error for a write that failed:
    /// the stop is not confirmed.
    pub(crate) fn confirmed(mut self) -> std::io::Result<()> {
        self.launch.take();
        let from = [
            LaunchState::Launching,
            LaunchState::Launched,
            LaunchState::Stopping,
        ];
        let (mut marked, mut route) = (false, None);
        self.launches.registry.change(&self.actor, |view| {
            let stop = view.stop_of(&self.uid)?;
            marked = true;
            let over = over(view.launch.as_ref(), &self.uid, &from);
            route = over.as_ref().map(|launch| launch.route.clone());
            let paid = |failed: Failed| Failed {
                owes: failed.owes.filter(|_| failed.actor_uid != self.uid),
                ..failed
            };
            let confirmed = View {
                launch: over.or_else(|| view.launch.clone()),
                failed: view.failed.clone().map(paid),
                stop: Some(ExplicitStop {
                    confirmed: true,
                    ..stop.clone()
                }),
                ..view.clone()
            };
            (confirmed != *view).then_some(confirmed)
        })?;
        if !marked {
            return Err(std::io::Error::other("the stop has no mark"));
        }
        if let Some(route) = route {
            self.launches.withdraw(&route, "stop");
        }
        Ok(())
    }

    /// `Launches::fence` for `read`, a read that `aim` gave `Step::Fence`
    /// for.
    pub(crate) fn fenced(mut self, read: &ateapi::Actor) {
        self.launch.take();
        self.launches
            .fence(&self.actor, &self.uid, activation(read));
    }

    /// The explicit stop does not end what `read` shows of its actor, and
    /// `cause` says why: the pending stop goes (`Launches::unmark`).
    pub(crate) fn refused(mut self, read: &ateapi::Actor, cause: &str) {
        let launch = self.launch.take();
        let state = uid_and_state(read).1;
        self.launches.unmark(&self.actor, &self.uid, state);
        if let Some(launch) = launch {
            self.left(&launch, cause);
        }
    }

    /// A read that shows the actor of the stop running, with the
    /// activation `names`, shows the boot of `launch`: the launch names an
    /// activation, and the read names the same one. A launch that names
    /// none has no such read. For an explicit stop the target in the
    /// registry is that boot too. A stop that reverts the actor has no
    /// such boot: a revert ends with the actor suspended, so an actor that
    /// runs after it has a later boot.
    fn runs(&self, launch: &Launched, names: Option<&str>) -> bool {
        let of_launch = launch.activation_uid.as_deref();
        if of_launch.is_none() || of_launch != names {
            return false;
        }
        if !self.explicit {
            return true;
        }
        let view = self.launches.registry.view(&self.actor);
        let stop = view.as_ref().and_then(|view| view.stop_of(&self.uid));
        let target = stop.filter(|stop| !stop.confirmed).map(|stop| &stop.target);
        matches!(target, Some(Target::Boot(boot)) if Some(boot.as_str()) == names)
    }

    /// The calls of the stop failed with `cause`, and `read` is one read
    /// of the actor after them. The boot of an actor that is suspended,
    /// crashed, gone or a later one of the name is over. For a stop with a
    /// launch, a read that shows the actor of an explicit stop in another
    /// boot than the one of its target ends the launch and the pending
    /// stop (`Launches::fence`).
    ///
    /// The boot of an actor that runs goes on, and its launch is `launched`
    /// again, when the read shows the boot of the stop (`runs`).
    ///
    /// Any other read says nothing, and the launch stays `stopping`: one
    /// that failed, one with no uid, and one of an actor in a state that
    /// says neither.
    ///
    /// Before each of these, a read that shows the actor of an explicit
    /// stop stopped (`confirms`) confirms the stop, with a launch or with
    /// none. After a write of it that failed, the mark stays pending and
    /// the launch stays as it is. A stop with no launch does only this
    /// with the read: for any other read its mark stays, with its target.
    pub fn failed(mut self, read: Result<&ateapi::Actor, &Status>, cause: &str) {
        if self.explicit && read.is_ok_and(|read| self.confirms(read)) {
            let actor = self.actor.clone();
            if let Err(err) = self.confirmed() {
                tracing::warn!(actor, %err, "the driver did not keep a stop as confirmed");
            }
            return;
        }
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
        if listed.is_some_and(|(uid, _)| uid.is_empty()) {
            self.left(
                &launch,
                &format!("{cause}; the read of the actor has no uid"),
            );
            return;
        }
        let running = match boot(&launch.actor_uid, listed) {
            Boot::Over(why) => {
                self.launches.retire_route(&self.actor, &launch.route, why);
                return;
            }
            Boot::Unsettled(state) => Err(state),
            Boot::Runs => Ok(()),
        };
        let names = read.ok().and_then(activation);
        if self.explicit && self.launches.fence(&self.actor, &self.uid, names) {
            return;
        }
        let same_boot = self.runs(&launch, names);
        match running {
            Err(state) => {
                let cause = format!("{cause}; the actor is {}", state.as_str_name());
                self.left(&launch, &cause);
            }
            Ok(()) if !same_boot => {
                let cause = format!("{cause}; the read does not show the boot of the stop");
                self.left(&launch, &cause);
            }
            Ok(()) => {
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

    /// `read` shows the actor of the stop stopped: it names the uid of the
    /// stop, the registry has the pending mark of that actor still, and
    /// the step of the mark for the read is `Step::Confirm`. No record
    /// changes: a read of a crashed actor writes no target here.
    fn confirms(&self, read: &ateapi::Actor) -> bool {
        let (uid, state) = uid_and_state(read);
        if uid != self.uid {
            return false;
        }
        let view = self.launches.registry.view(&self.actor);
        let stop = view.as_ref().and_then(|view| view.stop_of(&self.uid));
        let step = |stop: &ExplicitStop| lifecycle::stop(&stop.target, state, activation(read)).1;
        stop.is_some_and(|stop| !stop.confirmed && matches!(step(stop), Step::Confirm))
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
        control: Control,
    ) -> Arc<Self> {
        Arc::new(Self {
            supervision,
            registry,
            tickets,
            notices,
            order: Order::default(),
            issuer,
            front,
            control,
            boot: leaf::hex(&leaf::random::<8>()),
            revision: AtomicU64::new(0),
            unwritten: Mutex::default(),
        })
    }

    /// `FAILED_PRECONDITION` while the CA of the agents signs no
    /// certificate (`Issuer::check`): the agent of a boot would get no
    /// launch.
    pub fn can_launch(&self) -> Result<(), Status> {
        self.issuer.check().map_err(Status::failed_precondition)
    }

    /// The turn of a call that changes `actor` (`Order::take`).
    pub(crate) async fn turn(&self, actor: &str) -> Turn {
        self.order.take(actor).await
    }

    /// The pool stops the instance of `route`.
    pub fn withdraw(&self, route: &str, why: &str) {
        tracing::info!(route = %route, why = %why, "withdraw");
        self.supervision.withdraw(route);
    }

    /// The driver accepts an explicit stop of the sandbox of `actor`,
    /// before the first read of the stop: the entry gets the pending mark
    /// of the stop (`marked`), for the actor that the entry is of. No mark
    /// yet for an entry of no actor, which takes the uid of the read, and
    /// for a launch that is `launching` or `launched`: `stopping` writes
    /// that mark after the read, in its one write.
    pub(crate) fn mark(&self, actor: &str) -> std::io::Result<()> {
        let live = [LaunchState::Launching, LaunchState::Launched];
        let marked = self.registry.change(actor, |view| {
            let launch = view.launch.as_ref();
            let live = launch.is_some_and(|launch| live.contains(&launch.state));
            marked(view, view.uid().filter(|_| !live)?, false)
        });
        marked.map(|_| ())
    }

    /// True when the target of the actor `uid` (`aimed`) names another
    /// activation than `names`, the one of a read of the actor: the read
    /// proves a boot that is not the one of the target. One write then
    /// ends the launch of the actor that is `launched` or `stopping`, and
    /// its pending stop. The pool stops the instance of that launch after
    /// it. After a write that failed, the launch and the mark stay until
    /// the next stop or start.
    pub(crate) fn fence(&self, actor: &str, uid: &str, names: Option<&str>) -> bool {
        let from = [LaunchState::Launched, LaunchState::Stopping];
        let (mut proven, mut route) = (false, None);
        let fenced = self.registry.change(actor, |view| {
            let target = aimed(view, uid)?;
            proven = lifecycle::another_boot(target.activation(), names);
            let over = over(view.launch.as_ref(), uid, &from).filter(|_| proven);
            route = over.as_ref().map(|launch| launch.route.clone());
            let fenced = View {
                launch: over.or_else(|| view.launch.clone()),
                stop: None,
                ..view.clone()
            };
            (proven && fenced != *view).then_some(fenced)
        });
        match (fenced, route) {
            (Err(err), _) => {
                tracing::warn!(actor, %err, "the driver did not keep the end of a launch");
            }
            (Ok(_), Some(route)) => self.withdraw(&route, "the actor runs another boot"),
            (Ok(_), None) => {}
        }
        proven
    }

    /// The pending stop of the actor `uid` goes: the stop does not end
    /// what a read shows of the actor, which is in `state`. A confirmed
    /// stop stays. So does each stop for a read with no state, which is no
    /// evidence.
    ///
    /// The same write ends the launch of the actor that is `launched` or
    /// `stopping` when the read proves a boot after the one of the target
    /// of the actor (`aimed`), with a pending stop or with none. The pool
    /// stops its instance after it:
    /// - The stop began to revert the actor, and the actor runs or is in
    ///   a revert that the stop does not go on with. A revert ends with the
    ///   actor suspended.
    /// - The target names a boot, and the actor resumes. A read of the
    ///   stop or a launch showed the boot of the target, and an actor
    ///   resumes only after its boot ended.
    ///
    /// After a write that failed, the mark stays until the next stop or
    /// start.
    pub(crate) fn unmark(&self, actor: &str, uid: &str, state: ActorState) {
        let from = [LaunchState::Launched, LaunchState::Stopping];
        let mut route = None;
        let unmarked = self.registry.change(actor, |view| {
            let target = aimed(view, uid)?;
            let later = match state {
                ActorState::Unspecified => return None,
                ActorState::Running | ActorState::Suspending | ActorState::Reverting => {
                    matches!(target, Target::Revert(_))
                }
                ActorState::Resuming => target != Target::Unpinned,
                ActorState::Suspended | ActorState::Crashed | ActorState::Deleting => false,
            };
            let over = over(view.launch.as_ref(), uid, &from).filter(|_| later);
            route = over.as_ref().map(|launch| launch.route.clone());
            let unmarked = View {
                launch: over.or_else(|| view.launch.clone()),
                stop: None,
                ..view.clone()
            };
            (unmarked != *view).then_some(unmarked)
        });
        match (unmarked, route) {
            (Err(err), _) => {
                tracing::warn!(actor, %err, "the driver did not end the mark of a stop");
            }
            (Ok(_), Some(route)) => self.withdraw(&route, "the actor has a later boot"),
            (Ok(_), None) => {}
        }
    }

    /// A stop of the boot of `actor` begins, after the read `read` of the
    /// actor: a launch that is `launched` is `stopping`. `admit` refuses
    /// the route, and an end of the instance is no failure of the sandbox.
    /// The front keeps the connections that the sandbox has, and the pool
    /// keeps the instance: the actor still runs. The stop has the launch
    /// from the call of the registry that makes the change. A launch that
    /// is `retired` stays so, and the stop has no launch.
    ///
    /// `explicit` is true for a stop of the gateway, and false for the
    /// stop that a start makes of the boot before it. The same write gives
    /// the entry the mark of an explicit stop that it does not have yet
    /// (`marked`): the uid is the one that the entry is of, else the one
    /// of the read. A read that shows the actor of an explicit stop
    /// crashed proves its boot over: the same write ends the launch that
    /// is `launched` or `stopping`, after the mark has its target from it.
    /// The pool stops the instance, and the stop has no launch.
    ///
    /// `seen` is `Launches::seen` from before that read. Nothing, and no
    /// change, for `Since::Changed`. For `Since::Over` the stop has the
    /// route of `seen` as not live, as after its own write that ends the
    /// boot.
    pub fn stopping(
        self: &Arc<Self>,
        actor: &str,
        read: &ateapi::Actor,
        seen: &Seen,
        explicit: bool,
    ) -> std::io::Result<Option<Stop>> {
        let (of_read, state) = uid_and_state(read);
        let (mut boot, mut ended) = (None, None);
        // An actor with no launch has no boot.
        let mut since = seen.since(None, read);
        self.registry.change(actor, |view| {
            since = seen.since(view.launch.as_ref(), read);
            if since == Since::Changed {
                return None;
            }
            let launch = view.launch.clone().map(|launch| match launch.state {
                LaunchState::Launched => Launched {
                    state: LaunchState::Stopping,
                    ..launch
                },
                LaunchState::Stopping | LaunchState::Launching | LaunchState::Retired => launch,
            });
            let stopping = View {
                launch,
                ..view.clone()
            };
            let uid = view.uid().unwrap_or(of_read);
            let boots = [
                ActorState::Running,
                ActorState::Suspending,
                ActorState::Crashed,
                ActorState::Reverting,
            ];
            let later = uid == of_read && boots.contains(&state);
            let marked = explicit.then(|| marked(&stopping, uid, later)).flatten();
            let mut stopping = marked.unwrap_or(stopping);
            let crashed = explicit && state == ActorState::Crashed;
            let from = [LaunchState::Stopping];
            let over = over(stopping.launch.as_ref(), of_read, &from).filter(|_| crashed);
            if let Some(over) = over {
                ended = Some(over.route.clone());
                stopping.launch = Some(over);
            }
            let live = |launch: &&Launched| launch.state != LaunchState::Retired;
            boot = stopping.launch.as_ref().filter(live).cloned();
            (stopping != *view).then_some(stopping)
        })?;
        if since == Since::Changed {
            return Ok(None);
        }
        if let Some(route) = &ended {
            self.withdraw(route, CRASHED);
        }
        // The boot that the call saw is over, by this write or before it.
        let over = ended.is_some() || since == Since::Over;
        let of_launch = boot.as_ref().map(|launch| launch.actor_uid.clone());
        Ok(Some(Stop {
            launches: self.clone(),
            actor: actor.to_string(),
            uid: of_launch.unwrap_or_else(|| of_read.to_string()),
            launch: boot,
            explicit,
            seen: Seen(seen.0.clone().map(|(route, live)| (route, live && !over))),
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

    /// The launch of `actor` when a start with the generation `generation`
    /// is the start of its boot, sent again: the launch is `launched` and
    /// of the same generation of the gateway, the record has no explicit
    /// stop, and `read` shows the actor running with the activation that
    /// the launch names.
    #[must_use]
    pub(crate) fn started(
        &self,
        actor: &str,
        read: &ateapi::Actor,
        generation: &str,
    ) -> Option<Launched> {
        let view = self.registry.view(actor)?;
        let launch = view.launch?;
        let boot = launch.activation_uid.as_deref()?;
        let runs = uid_and_state(read).1 == ActorState::Running && activation(read) == Some(boot);
        let again = gateway_generation(&launch.generation) == gateway_generation(generation);
        let live = launch.state == LaunchState::Launched && view.stop.is_none();
        (live && runs && again).then_some(launch)
    }

    /// The boot of `actor` with a launch is over, whatever its state: the
    /// pool stops its instance. The launch is `retired` in this process
    /// also when the registry takes no write. The caller has the turn of
    /// `actor`.
    pub fn retire(&self, actor: &str, why: &str) {
        let launch = self.registry.launch(actor);
        if let Some(launch) = launch.filter(|launch| launch.state != LaunchState::Retired) {
            self.retire_route(actor, &launch.route, why);
            self.registry.fence(actor);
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

    /// The start of the launch `(uid, route, generation)` of `actor` worked:
    /// the entry has no cause and no explicit stop from now on. Nothing
    /// for another launch, and for one that is not `launched`. After a
    /// write that failed the start worked all the same: its launch
    /// superseded that cause and took the place of that stop.
    pub(crate) fn replaced(&self, actor: &str, uid: &str, route: &str, generation: &str) {
        let cleared = self.registry.change(actor, |view| {
            let launch = view.launch.as_ref()?;
            let own =
                launch.actor_uid == uid && launch.route == route && launch.generation == generation;
            let clear = view.failed.is_some() || view.stop.is_some();
            if !own || launch.state != LaunchState::Launched || !clear {
                return None;
            }
            Some(View {
                failed: None,
                stop: None,
                ..view.clone()
            })
        });
        if let Err(err) = cleared {
            tracing::warn!(actor, %err, "the driver did not clear the cause of an earlier boot");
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
    ///
    /// `publish` gives the manifest to the agents that wait for it. It
    /// runs with the lock of the tickets, in the section that makes the
    /// launch `launched`: a cause of the start comes before both or after
    /// both.
    pub async fn launch(
        self: &Arc<Self>,
        actor: &str,
        uid: &str,
        launch: &Launch,
        workdir: &str,
        key: &leaf::ClientKey,
        publish: impl FnOnce(&Manifest),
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
            cut_resume: false,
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
        // No member and no time limit: the pool chooses the member.
        let placed = self
            .supervision
            .launch(&registration, None, None, persist)
            .await;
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
        let manifest = launch.manifest(Relay {
            listen: CONTROL_ADDRESS,
            host: self.front.host.clone(),
            port: self.front.port,
            ca_pem: self.front.ca_pem.clone(),
            cert_pem: leaf.pem,
        });
        // The start of the boot goes on, and the boot is not over.
        let launched = self.tickets.while_held(actor, uid, &launch.generation, || {
            let launching = [LaunchState::Launching];
            let moved = self
                .registry
                .move_launch(actor, route, &launching, LaunchState::Launched);
            let launched = matches!(moved, Ok(Some(_)));
            if launched {
                publish(&manifest);
            }
            launched
        });
        if launched != Some(true) {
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
        Ok(manifest)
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
    /// The process before this one can have ended in the resume of that
    /// boot, and Substrate then keeps the actor RESUMING with its worker
    /// until a ResumeActor goes on with it: a task does that
    /// (`end_resume`), also for a `retired` launch with `cut_resume` of a
    /// process before this one. No call goes from here. A launch that is
    /// `stopping` stays so: a stop of the gateway ends it, or makes it
    /// live again. The suspend that the driver owes for a failed boot goes
    /// on (`repair`).
    pub fn recover(self: &Arc<Self>) {
        for (actor, view) in self.registry.views() {
            if let Some(debt) = owed(&view) {
                tokio::spawn(self.clone().repair(actor, debt.clone()));
            }
        }
        for (actor, launch) in self.registry.launches() {
            let view = self.registry.view(&actor).unwrap_or_default();
            let failed = of_boot(&view, &launch);
            match launch.state {
                LaunchState::Launching => {
                    if let Err(err) = self.cut(&actor, &launch) {
                        tracing::warn!(actor = %actor, %err, "the driver did not keep the end of a launch");
                        self.unwritten().insert(actor.clone());
                    }
                    self.withdraw(&launch.route, "the driver started again");
                    tokio::spawn(self.clone().end_resume(actor, launch));
                }
                LaunchState::Retired if launch.cut_resume => {
                    tokio::spawn(self.clone().end_resume(actor, launch));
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

    fn unwritten(&self) -> MutexGuard<'_, HashSet<String>> {
        self.unwritten
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// One write ends the launch `boot` of `actor`, which the driver
    /// found `launching` when it started, and keeps that the driver goes
    /// on with the resume of that boot. Nothing for another launch of the
    /// entry, and for that launch in another state. True when the entry
    /// has that launch with `cut_resume` after it.
    fn cut(&self, actor: &str, boot: &Launched) -> std::io::Result<bool> {
        self.registry.change_launch(actor, |launch| {
            let launching = same_boot(launch, boot) && launch.state == LaunchState::Launching;
            launching.then(|| Launched {
                state: LaunchState::Retired,
                cut_resume: true,
                ..launch.clone()
            })
        })?;
        let launch = self.registry.launch(actor);
        Ok(launch.is_some_and(|launch| same_boot(&launch, boot) && launch.cut_resume))
    }

    /// True while the driver goes on with a resume of `actor` that a
    /// restart of the driver cut (`end_resume`): the launch of the entry
    /// has `cut_resume`, or it is `launching` from before that restart and
    /// the write that ends it did not pass yet.
    pub(crate) fn ends_resume(&self, actor: &str) -> bool {
        let launch = self.registry.launch(actor);
        launch.is_some_and(|launch| match launch.state {
            LaunchState::Retired => launch.cut_resume,
            LaunchState::Launching => self.unwritten().contains(actor),
            LaunchState::Launched | LaunchState::Stopping => false,
        })
    }

    /// The driver goes on with the resume of `boot`, the launch of `actor`
    /// that it found `launching` when it started, until a read shows the
    /// actor not RESUMING: a try with the turn of the actor
    /// (`try_end_resume`), then a wait that doubles to `REPAIR_LIMIT`. No
    /// agent gets the manifest of that boot from this process. A start of
    /// the actor gets no ticket before this task ends (`ends_resume`).
    pub(crate) async fn end_resume(self: Arc<Self>, actor: String, boot: Launched) {
        let mut wait = REPAIR_WAIT;
        loop {
            let turn = self.turn(&actor).await;
            let ended = self.try_end_resume(&actor, &boot).await;
            drop(turn);
            if ended {
                return;
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(REPAIR_LIMIT);
        }
    }

    /// One try of `end_resume`. The caller has the turn of the actor. The
    /// write that ends the launch goes first, when it did not pass yet,
    /// and nothing goes to Substrate before it is on the disk. Then a
    /// fresh read of the actor (`cut_of`). `ResumeActor` goes only for an
    /// actor that is RESUMING, and names the uid and the version of that
    /// read: Substrate refuses it for an actor that changed after the
    /// read. The result of the call ends nothing: the read of the next
    /// try does. True when the entry has no such launch with `cut_resume`
    /// after it: a read showed the resume over and the write of that
    /// passed, the record is gone, or it has another launch.
    async fn try_end_resume(&self, actor: &str, boot: &Launched) -> bool {
        match self.cut(actor, boot) {
            Ok(cut) => {
                self.unwritten().remove(actor);
                if !cut {
                    return true;
                }
            }
            Err(err) => {
                tracing::warn!(actor, %err, "the driver did not keep the end of a launch");
                return false;
            }
        }
        let object = ateapi::ObjectRef {
            atespace: self.control.atespace.clone(),
            name: actor.to_string(),
        };
        let get = ateapi::GetActorRequest {
            actor: Some(object.clone()),
        };
        let read = match self.control.client.get_actor(get).await {
            Ok(read) => Some(read),
            Err(status) if status.code() == Code::NotFound => None,
            Err(status) => {
                tracing::warn!(actor, %status, "no read for a resume that a restart of the driver cut");
                return false;
            }
        };
        let version = match cut_of(&boot.actor_uid, read.as_ref()) {
            Cut::Over(why) => return self.resume_ended(actor, boot, why),
            Cut::Unknown => return false,
            Cut::Resume(version) => version,
        };
        tracing::info!(
            actor,
            version,
            "the driver goes on with a resume that a restart of the driver cut"
        );
        let uid = boot.actor_uid.clone();
        let resume = ateapi::ResumeActorRequest {
            actor: Some(object),
            options: Some(ateapi::resume_actor_request::Options { version, uid }),
        };
        if let Err(status) = self.control.client.resume_actor(resume).await {
            tracing::info!(actor, %status, "a resume that a restart of the driver cut failed");
        }
        false
    }

    /// A read showed the resume of `boot` over, and `why`: one write takes
    /// `cut_resume` from the launch. False after a write that failed.
    fn resume_ended(&self, actor: &str, boot: &Launched, why: &str) -> bool {
        let ended = self.registry.change_launch(actor, |launch| {
            (same_boot(launch, boot) && launch.cut_resume).then(|| Launched {
                cut_resume: false,
                ..launch.clone()
            })
        });
        match ended {
            Ok(_) => {
                tracing::info!(
                    actor,
                    why,
                    "the resume that a restart of the driver cut is over"
                );
                true
            }
            Err(err) => {
                tracing::warn!(actor, %err, "the driver did not keep the end of a resume");
                false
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
    use crate::fake::FakeControl;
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
        let fake = Arc::new(FakeControl::default());
        pooled_of(registry, tickets, notices, fake, ca("agents"), now)
    }

    /// The control API `fake`, for the actors of the atespace `ws`.
    fn control(fake: Arc<FakeControl>) -> Control {
        Control {
            client: fake,
            atespace: "ws".to_string(),
        }
    }

    /// Against `fake`, with `agents_ca` as the CA of the agents, and `now`
    /// as its clock.
    pub(crate) fn pooled_of(
        registry: Arc<Registry>,
        tickets: Arc<Tickets>,
        notices: Notices,
        fake: Arc<FakeControl>,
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
            control(fake),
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
            self.stopping(id, &read, &self.seen(id), false)
                .unwrap()
                .unwrap()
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
            let publish = |_: &Manifest| ();
            self.launches
                .launch(id, "u1", &launch, "/app", &key, publish)
                .await
        }

        /// The record of a launch of the sandbox `id` that the pool took.
        pub(crate) async fn launched(&self, id: &str) -> Launched {
            self.launch(id, &client_key().1).await.unwrap();
            self.registry.launch(id).unwrap()
        }

        /// `launched`, for the boot `activation` of the actor.
        pub(crate) async fn bound(&self, id: &str, activation: &str) -> Launched {
            self.launched(id).await;
            self.bind(id, activation)
        }

        /// The start of the sandbox `id` read the boot of its launch:
        /// `activation`. The record of the launch.
        pub(crate) fn bind(&self, id: &str, activation: &str) -> Launched {
            let launch = self.registry.launch(id).unwrap();
            let (uid, route, generation) = (&launch.actor_uid, &launch.route, &launch.generation);
            let bound = self
                .registry
                .bind_activation(id, uid, route, generation, activation);
            bound.unwrap().unwrap()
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
            let view = self.registry.view(id).unwrap();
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

    /// The actor `name` as Substrate has it while it runs the boot
    /// `activation`.
    pub(crate) fn running(name: &str, uid: &str, activation: &str) -> ateapi::Actor {
        let mut actor = actor(name, uid, ActorState::Running);
        actor.status.as_mut().unwrap().worker_assignment = Some(ateapi::WorkerAssignment {
            actor_activation_uid: activation.to_string(),
            ..Default::default()
        });
        actor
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
                control(Arc::default()),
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
            .launch("s1", "u1", &second, "/app", &key, |_| ())
            .await;
        launched.unwrap();
        let record = pooled.registry.launch("s1").unwrap();
        assert_eq!(
            (record.state, &record.route),
            (LaunchState::Launched, &second.route)
        );

        let late = pooled
            .launches
            .launch("s1", "u1", &first, "/app", &key, |_| ())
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
        let launch = pooled.bound("s1", "x1").await;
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

        // The suspend of the actor failed, and the actor runs the boot of
        // the launch: the launch is as it was before.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let runs = running("s1", "u1", "x1");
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
    async fn the_first_write_of_an_explicit_stop_ends_the_launch_of_a_crashed_actor() {
        // A stop of the gateway, and the stop of a start.
        for explicit in [true, false] {
            let pooled = pooled();
            let launch = pooled.bound("s1", "x1").await;
            let launches = &pooled.launches;
            let read = actor("s1", "u1", ActorState::Crashed);
            let stop = launches.stopping("s1", &read, &launches.seen("s1"), explicit);
            let stop = stop.unwrap().unwrap();
            let view = pooled.registry.view("s1").unwrap();
            // The mark has the boot of the launch as its target.
            let mark = explicit.then(|| ExplicitStop {
                actor_uid: "u1".to_string(),
                target: Target::Boot("x1".to_string()),
                confirmed: false,
            });
            assert_eq!(view.stop, mark, "{explicit}");
            let state = if explicit {
                LaunchState::Retired
            } else {
                LaunchState::Stopping
            };
            assert_eq!(pooled.state("s1"), state, "{explicit}");
            assert_eq!(stop.has_launch(), !explicit, "{explicit}");
            assert_eq!(pooled.withdrawn(&launch.route), explicit, "{explicit}");
        }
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
        let runs = |activation: &str| Ok(running("s1", "u1", activation));
        // The activation that the launch names, the read, and the state of
        // the launch after it.
        let rows: [(Option<&str>, Result<ateapi::Actor, Status>, LaunchState); 12] = [
            (Some("x1"), runs("x1"), Live),
            // Only a read that names the activation of the launch shows
            // its boot.
            (Some("x1"), runs("x2"), Stopping),
            (Some("x1"), read("u1", ActorState::Running), Stopping),
            (None, runs("x1"), Stopping),
            (None, read("u1", ActorState::Running), Stopping),
            (Some("x1"), read("u1", ActorState::Suspended), Retired),
            (Some("x1"), read("u1", ActorState::Crashed), Retired),
            (Some("x1"), read("u2", ActorState::Running), Retired),
            (None, Err(Status::not_found("Actor s1 not found")), Retired),
            (Some("x1"), read("u1", ActorState::Suspending), Stopping),
            (None, Err(Status::unavailable("no connection")), Stopping),
            // A read with no uid shows no later actor.
            (Some("x1"), read("", ActorState::Running), Stopping),
        ];
        for (activation, read, after) in rows {
            let pooled = pooled();
            let launch = match activation {
                Some(activation) => pooled.bound("s1", activation).await,
                None => pooled.launched("s1").await,
            };
            let stop = pooled.launches.stop("s1", "u1");
            stop.failed(read.as_ref(), "the suspend failed");
            let record = Launched {
                state: after,
                ..launch.clone()
            };
            let case = format!("{activation:?} {read:?}");
            assert_eq!(pooled.registry.launch("s1"), Some(record), "{case}");
            assert_eq!(pooled.withdrawn(&launch.route), after == Retired, "{case}");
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
                .stopping("s1", &read, &seen, false)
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
                .stopping("s1", &read, &seen, false)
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
                    pinned_node: None,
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
        let (route, generation) = (&stops.route, &stops.generation);
        let bound = registry.bind_activation("s3", "u1", route, generation, "x1");
        bound.unwrap().unwrap();
        let stop = pooled.launches.stop("s3", "u1");
        stop.failed(Ok(&running("s3", "u1", "x1")), "the suspend failed");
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
