// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the supervisor pool says about an instance, in the driver's words.

use openshell_core::driver_utils::{
    WORKSPACE_VALIDATION_ERROR_CONTEXT, WORKSPACE_VALIDATION_FAILED_MESSAGE,
};
use openshell_supervisor_control::{
    InstanceOwner, ObservedInstance, SandboxInstancePhaseReport, SandboxInstanceStatusReport,
};
use sha2::{Digest, Sha256};

use crate::leaf;

pub(crate) const SUPERVISOR_FAILED: &str = "the supervisor of the sandbox failed";

/// A name of the process that has an instance, which says nothing about
/// the process.
pub(crate) fn owner_tag(owner: &InstanceOwner) -> String {
    let mut hash = Sha256::new();
    hash.update(owner.member_id.as_bytes());
    hash.update([0]);
    hash.update(owner.process_id.as_bytes());
    leaf::hex(&hash.finalize()[..8])
}

/// What the pool says about the instance of `sandbox`, as a word.
pub(crate) fn reading(observed: &ObservedInstance, sandbox: &str) -> &'static str {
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

/// What a reading of an instance that the pool does not supervise means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Gone {
    /// The member reports that the instance failed: the text for the
    /// sandbox, which is not the text of the member.
    Ended(String),
    /// The member reports that the instance exited, with this exit code.
    Exited(i32),
    /// No member hosts the instance.
    Absent,
    /// The pool knows nothing now.
    Unknown,
}

pub(crate) fn gone(observed: &ObservedInstance, sandbox: &str) -> Gone {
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
                SandboxInstancePhaseReport::Exited { exit_code } => Gone::Exited(exit_code),
                _ => Gone::Unknown,
            }
        }
        ObservedInstance::Reported(_) | ObservedInstance::Absent => Gone::Absent,
        ObservedInstance::Pending | ObservedInstance::NoHost => Gone::Unknown,
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;

    use openshell_supervisor_control::proto::{SandboxInstanceAssignment, SandboxInstanceStatus};
    use openshell_supervisor_control::{
        ActivationRequest, InstancePlacement, MemberView, PlacementFuture, PlacementRequest,
        PreparationRelease, PreparationRequest, PreparationRetirement, PreparationRevision,
        PreparedRuntime, SupervisorHostController,
    };

    use super::*;

    pub(crate) const MEMBER: &str = "member-1";
    pub(crate) const PROCESS: &str = "process-1";
    pub(crate) const ADDRESS: &str = "10.0.0.7:5500";

    type Hook = Box<dyn FnOnce() + Send>;

    /// The durable records of a pool with one member, which takes each
    /// launch.
    pub(crate) struct Placement {
        pub(crate) controller: SupervisorHostController,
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

    pub(crate) fn status(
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
                    node: None,
                });
            }
            let owner = InstanceOwner {
                member_id: MEMBER.to_string(),
                process_id: PROCESS.to_string(),
                auth_epoch: request.auth_epoch,
                supervisor_instance_id: None,
                takeover: None,
                pinned_node: None,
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

        fn record_recovered(
            &self,
            _: SandboxInstanceAssignment,
            _: Option<String>,
        ) -> PlacementFuture {
            unused()
        }
    }
}
