// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Paths, ports and addresses inside the actor. The driver writes them here
//! only; the launcher has its own copy (`runtime/launcher.py`).

use std::net::{Ipv4Addr, SocketAddrV4};

/// Every Substrate actor has this address (`internal/ateworker/actornet`).
/// The supervisor listens on it and the sandbox dials it: OpenShell refuses
/// a boundary listener on loopback and a supervisor peer on the sandbox's
/// own address, and the two containers share the guest's network namespace.
pub const CONTROL_ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(169, 254, 17, 2), 17777);

/// The stock supervisor image has its binary here.
pub const SUPERVISOR_BINARY: &str = "/openshell-supervisor";

/// The files of the supervisor, on its container's own filesystem: the
/// workload does not see them. The stock image lets each user write `/tmp`.
pub const SUPERVISOR_DIR: &str = "/tmp/openshell-supervisor";

/// The stock sandbox image is an image volume of the sandbox container.
pub const RUNTIME_DIR: &str = "/.openshell/runtime";
pub const SANDBOX_BINARY: &str = "/.openshell/runtime/openshell-sandbox";

/// The workload's working directory and home.
pub const WORKDIR: &str = "/sandbox";

/// Seconds that a child has to end after SIGTERM.
pub const STOP_GRACE_SECS: u64 = 10;

/// The first process of both containers. Its one argument is the role, which
/// is the container's name.
pub const LAUNCHER: [&str; 2] = ["python3", "/opt/openshell-substrate/launcher.py"];

/// Where each launcher answers its container's wakeup probe.
pub const PROBE_PATH: &str = "/healthz";
pub const SANDBOX_PROBE_PORT: i32 = 17902;
pub const SUPERVISOR_PROBE_PORT: i32 = 17901;

/// The durable directory that both containers mount.
pub const SOCKET_DIR: &str = "/run/openshell";

/// Where openshell-sandbox puts the supervisor's CA for the workload.
pub const SUPERVISOR_CA_DIR: &str = "/run/openshell-supervisor-ca";

/// Who this actor is, from Substrate, correct after a restore from the
/// shared snapshot.
pub const IDENTITY_DIR: &str = "/run/ate";
pub const ACTOR_NAME_FILE: &str = "actor-name";
pub const ATESPACE_FILE: &str = "atespace";
pub const ACTOR_UID_FILE: &str = "actor-uid";

/// The files of openshell-sandbox, for the workload's identity only.
pub const SANDBOX_DIR: &str = "/.openshell/channel/sandbox";

/// The sandbox process's uid and gid; the sandbox image fixes them.
pub const SANDBOX_UID: u32 = 65532;
