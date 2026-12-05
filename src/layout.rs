// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Paths, ports and addresses inside the actor. The driver writes them here
//! only; the launcher has its own copy (`runtime/launcher.py`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// Every Substrate actor has this address (`internal/ateworker/actornet`).
/// The supervisor listens on it and the sandbox dials it: OpenShell refuses
/// a boundary listener on loopback and a supervisor peer on the sandbox's
/// own address, and the two containers share the guest's network namespace.
pub const CONTROL_ADDRESS: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 17, 2)), 17777);

/// The first process of both containers. Its one argument is the role, which
/// is the container's name.
pub const LAUNCHER: [&str; 2] = ["python3", "/opt/openshell-substrate/launcher.py"];

/// Where each launcher answers its container's wakeup probe.
pub const PROBE_PATH: &str = "/healthz";
pub const SANDBOX_PROBE_PORT: i32 = 17902;
pub const SUPERVISOR_PROBE_PORT: i32 = 17901;

/// The durable directory that both containers mount.
pub const SOCKET_DIR: &str = "/run/openshell";

/// A durable directory of the sandbox container.
pub const SUPERVISOR_CA_DIR: &str = "/run/openshell-supervisor-ca";

/// Who this actor is, from Substrate, correct after a restore from the
/// shared snapshot.
pub const IDENTITY_DIR: &str = "/run/ate";
pub const ACTOR_NAME_FILE: &str = "actor-name";
pub const ATESPACE_FILE: &str = "atespace";
pub const ACTOR_UID_FILE: &str = "actor-uid";

/// Where the launcher puts the sandbox's half inside its container.
pub const SANDBOX_DIR: &str = "/.openshell/channel/sandbox";

/// The sandbox process's uid and gid; the sandbox image fixes them.
pub const SANDBOX_UID: u32 = 65532;
