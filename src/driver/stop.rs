// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The calls of a stop, and what their end makes of the launch of the boot.

use std::time::Duration;

use tonic::Status;

use super::{SubstrateComputeDriver, launch_changed, state_of, stop_refused, uid_of};
use crate::launches::{Seen, Since, Stop};
use crate::{ateapi, lifecycle};

impl SubstrateComputeDriver {
    /// The calls of `lifecycle::stop` for the actor as `read` has it, for a
    /// stop that took `seen` before its first read. No call for a suspended
    /// actor whose boot is over (`Since::Over`): the actor is stopped, and
    /// its launch is `retired`. That stop ends as stopped also when a start
    /// of the actor is under way: a stop and a start that overlap need not
    /// end `ABORTED`.
    fn stop_calls(
        &self,
        actor: &str,
        seen: &Seen,
        read: &ateapi::Actor,
    ) -> Result<&'static [lifecycle::Call], StopError> {
        let state = state_of(read);
        match self.launches.since(actor, seen, read) {
            Since::Changed => Err(StopError::Changed),
            Since::Over if state == ateapi::ActorState::Suspended => Ok(&[]),
            Since::Over | Since::Same => Ok(lifecycle::stop(state)),
        }
    }

    /// The calls of `stop_calls`, for the stop `stop` of the actor as
    /// `read` has it. `seen` is the one of `stop`.
    ///
    /// `ABORTED` from Substrate means the actor is not as the driver read
    /// it, another operation holds it, or its checkpoint met a snapshot
    /// conflict. The driver reads and decides one more time, for the boot
    /// that the stop saw before its first read. No call goes to the actor
    /// of the stop when that read shows a state in which Substrate stops
    /// no actor: the actor can run again when the call comes.
    pub(super) async fn checkpoint(
        &self,
        actor: &ateapi::ObjectRef,
        stop: &Stop,
        read: &ateapi::Actor,
        seen: &Seen,
    ) -> Result<(), StopError> {
        let calls = self.stop_calls(&actor.name, seen, read)?;
        match self.send_stop(stop, actor, read, calls).await {
            Err(StopError::Call(status)) if status.code() == tonic::Code::Aborted => {
                let read = self.read(actor).await.map_err(StopError::Call)?;
                let calls = self.stop_calls(&actor.name, seen, &read)?;
                let state = state_of(&read);
                if stop.actor_uid() == uid_of(&read) && lifecycle::stop_is_refused(state) {
                    return Err(StopError::Refused(Box::new(read)));
                }
                self.send_stop(stop, actor, &read, calls).await
            }
            result => result,
        }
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
        sent.map_err(StopError::Call)
    }

    /// The calls of `stop` ended with `ended`. The pool stops the instance
    /// of a boot that is over: `why`, or the name has a later actor, which
    /// a read showed. After a call or a read that failed, one more read of
    /// the actor says what the launch of the boot is now: `Stop::failed`.
    /// `StopError::Refused` has that read. `StopError::Changed` changes no
    /// record.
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
            Err(StopError::Call(status)) => {
                if stop.has_launch() {
                    let read = self.read(actor).await;
                    stop.failed(read.as_ref(), status.message());
                }
                Err(status)
            }
            Err(StopError::Refused(read)) => {
                let status = stop_refused(&actor.name, state_of(&read));
                stop.failed(Ok(read.as_ref()), status.message());
                Err(status)
            }
            Err(StopError::Changed) => Err(launch_changed(&actor.name)),
        }
    }
}

/// Why the calls of a stop did not end the boot.
pub(super) enum StopError {
    /// A read shows another actor under the name than the one of the
    /// stop. No call went to it.
    LaterActor,
    /// A call or a read failed.
    Call(Status),
    /// The read after an `ABORTED` call shows the actor of the stop in a
    /// state in which Substrate stops no actor. No call went to it.
    Refused(Box<ateapi::Actor>),
    /// A read shows that the boot is not the one that the stop saw
    /// (`Since::Changed`). No call went to the actor after that read.
    Changed,
}
