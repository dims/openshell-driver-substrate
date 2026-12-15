// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The calls of a stop, and what their end makes of the launch of the boot
//! and of the mark of an explicit stop.

use std::time::Duration;

use tonic::Status;

use super::{
    SubstrateComputeDriver, launch_changed, registry_error, state_of, stop_refused, uid_of,
};
use crate::ateapi;
use crate::launches::{Seen, Since, Stop, activation};
use crate::lifecycle::{self, Step};
use crate::registry::View;

impl SubstrateComputeDriver {
    /// An explicit stop of the sandbox of `actor`, for a call that has the
    /// turn of the actor. It is Ok only when the registry has the stop as
    /// confirmed.
    ///
    /// The registry has the pending mark of the stop before a call goes to
    /// Substrate. The first read goes before an answer, and its `NOT_FOUND`
    /// goes back as it is. A stop for an actor with no entry is refused: a
    /// name does not say which actor the gateway made.
    ///
    /// Each call follows a read and names its uid and its version
    /// (`decides`). `ABORTED` from Substrate means the actor is not as the
    /// driver read it, another operation holds it, or its checkpoint met a
    /// snapshot conflict. The driver reads and decides one more time, with
    /// each check of the first read. A boot that the stop ended itself is
    /// no change of the launch there (`Stop::seen`).
    pub(super) async fn stop(&self, actor: &ateapi::ObjectRef) -> Result<(), Status> {
        let name = &actor.name;
        let unkept = |e: std::io::Error| registry_error(name, &e);
        let seen = self.launches.seen(name);
        self.launches.mark(name).map_err(unkept)?;
        let mut read = self.read(actor).await?;
        self.decides(name, &read, &seen)?;
        // Before the launch is `stopping`: Substrate refuses a stop for the
        // state of this read. An entry with no mark yet has the target that
        // its mark would have.
        let state = state_of(&read);
        if lifecycle::stop_is_refused(state) {
            let uid = uid_of(&read);
            if self.launches.fence(name, uid, activation(&read)) {
                return Err(another_boot(name, &read));
            }
            self.launches.unmark(name, uid, state);
            return Err(stop_refused(name, state));
        }
        // The front admits the route of the boot no more. The pool has the
        // instance until the actor stopped: the sandbox ends with its
        // supervisor there.
        let stop = self.launches.stopping(name, &read, &seen, true);
        let mut stop = stop.map_err(unkept)?.ok_or_else(|| launch_changed(name))?;
        let mut again = true;
        loop {
            let call = match stop.aim(&read).map_err(unkept)? {
                Step::Confirm => break,
                Step::Call(call) => call,
                Step::Fence => {
                    stop.fenced(&read);
                    return Err(another_boot(name, &read));
                }
                Step::Wait => {
                    let version = read.metadata.as_ref().map_or(0, |m| m.version);
                    let missing = if version <= 0 {
                        "version"
                    } else {
                        "activation"
                    };
                    return Err(Status::unavailable(format!(
                        "a read of actor {name} names no {missing}: the stop sends no call for it"
                    )));
                }
                Step::Refuse => {
                    let state = state_of(&read);
                    let status = if lifecycle::stop_is_refused(state) {
                        stop_refused(name, state)
                    } else {
                        Status::failed_precondition(format!(
                            "actor {name} is {} after this stop began to revert it: the stop ends no later boot",
                            state.as_str_name()
                        ))
                    };
                    stop.refused(&read, status.message());
                    return Err(status);
                }
            };
            let status = match self.send(actor, &read, &[call], Duration::ZERO).await {
                Ok(_) => break,
                Err(status) => status,
            };
            if !again || status.code() != tonic::Code::Aborted {
                return Err(self.stop_failed(stop, actor, status).await);
            }
            again = false;
            read = match self.read(actor).await {
                Ok(read) => read,
                Err(status) => return Err(self.stop_failed(stop, actor, status).await),
            };
            self.decides(name, &read, stop.seen())?;
        }
        stop.confirmed().map_err(unkept)
    }

    /// An explicit stop of the sandbox of `actor`, which took `seen` before
    /// its first read, can decide by `read`. If not, in this order:
    /// - `UNAVAILABLE` for a read with no uid. It is no evidence: it shows
    ///   no later actor, and Substrate checks no guard that is empty. No
    ///   record changes.
    /// - `FAILED_PRECONDITION` when the registry has no entry, and when the
    ///   read shows another actor than the one that the entry is of. No
    ///   call goes to that actor, and no record names it. The launch of the
    ///   entry is over: the pool stops its instance.
    /// - `ABORTED` for `Since::Changed`. No record changes.
    fn decides(&self, actor: &str, read: &ateapi::Actor, seen: &Seen) -> Result<(), Status> {
        let uid = uid_of(read);
        if uid.is_empty() {
            return Err(Status::unavailable(format!(
                "a read of actor {actor} names no uid: the stop sends no call for it"
            )));
        }
        let Some(view) = self.registry.view(actor) else {
            return Err(Status::failed_precondition(format!(
                "the driver has no sandbox for the actor {actor} with the uid {uid}"
            )));
        };
        self.is_of(actor, &view, uid)?;
        if self.launches.since(actor, seen, read) == Since::Changed {
            return Err(launch_changed(actor));
        }
        Ok(())
    }

    /// `FAILED_PRECONDITION` when `view`, the entry of the sandbox of
    /// `actor`, is of another actor than `uid`, the one of a read. No call
    /// goes to that actor, and no record names it. The launch of the entry
    /// is over: the pool stops its instance. Ok for an entry of no actor.
    pub(super) fn is_of(&self, actor: &str, view: &View, uid: &str) -> Result<(), Status> {
        let Some(kept) = view.uid().filter(|kept| *kept != uid) else {
            return Ok(());
        };
        self.launches.retire(actor, "the name has a later actor");
        Err(Status::failed_precondition(format!(
            "the sandbox of {actor} is of the actor with the uid {kept}, and the name has the actor with the uid {uid}"
        )))
    }

    /// Sends `calls`, which end the boot of `stop`, for the actor as `read`
    /// has it. No call goes to another actor than the one of `stop`.
    pub(super) async fn send_stop(
        &self,
        stop: &Stop,
        actor: &ateapi::ObjectRef,
        read: &ateapi::Actor,
        calls: &[lifecycle::Call],
    ) -> Result<(), StopError> {
        if !calls.is_empty() && stop.actor_uid() != uid_of(read) {
            return Err(StopError::LaterActor);
        }
        let sent = self.send(actor, read, calls, Duration::ZERO).await;
        sent.map(|_| ()).map_err(StopError::Call)
    }

    /// A call or a read of `stop` failed with `status`, which this returns.
    /// One more read of the actor says what the launch of the boot is now,
    /// and confirms an explicit stop whose actor it shows stopped:
    /// `Stop::failed`. An explicit stop makes that read with no launch
    /// too. It is one read: when it fails, or shows an actor that stops
    /// only after it, the mark stays pending until the next stop of the
    /// sandbox.
    async fn stop_failed(&self, stop: Stop, actor: &ateapi::ObjectRef, status: Status) -> Status {
        if stop.has_launch() || stop.explicit() {
            let read = self.read(actor).await;
            stop.failed(read.as_ref(), status.message());
        }
        status
    }

    /// The calls of `stop`, the stop that a start makes of the boot before
    /// it, ended with `ended`. The pool stops the instance of a boot that
    /// is over: `why`, or the name has a later actor, which a read showed.
    /// `stop_failed` is for a call that failed.
    pub(super) async fn stop_ended(
        &self,
        stop: Stop,
        actor: &ateapi::ObjectRef,
        ended: Result<(), StopError>,
        why: &str,
    ) -> Result<(), Status> {
        match ended {
            Ok(()) => {
                stop.stopped(why);
                Ok(())
            }
            Err(StopError::LaterActor) => {
                stop.stopped("the name has a later actor");
                Err(Status::aborted(format!(
                    "the name {} has a later actor",
                    actor.name
                )))
            }
            Err(StopError::Call(status)) => Err(self.stop_failed(stop, actor, status).await),
        }
    }
}

/// `FAILED_PRECONDITION` for an explicit stop of `name` whose target is
/// another boot than the one that `read` shows.
fn another_boot(name: &str, read: &ateapi::Actor) -> Status {
    Status::failed_precondition(format!(
        "actor {name} has the activation {}, and this stop is of another one",
        activation(read).unwrap_or_default()
    ))
}

/// Why the calls of the stop of a start did not end the boot.
pub(super) enum StopError {
    /// A read shows another actor under the name than the one of the
    /// stop. No call went to it.
    LaterActor,
    /// A call failed.
    Call(Status),
}
