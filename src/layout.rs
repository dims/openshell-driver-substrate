// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Paths, ports, addresses and identities inside the actor. The agent gets
//! each of them from the driver, in its arguments or in a manifest, so no
//! image has a copy.

use std::net::{Ipv4Addr, SocketAddrV4};

/// Every Substrate actor has this address (`internal/ateworker/actornet`).
/// The supervisor listens on it and the sandbox dials it: OpenShell refuses
/// a boundary listener on loopback and a supervisor peer on the sandbox's
/// own address, and the two containers share the guest's network namespace.
pub const CONTROL_ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(169, 254, 17, 2), 17777);

/// Substrate's resolver in every actor (`ActorVethGateway` in
/// `internal/ateworker/actornet`). The agent asks it for the driver's address.
pub const ACTOR_DNS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(169, 254, 17, 1), 53);

/// The workload's resolver is the sandbox's DNS relay. The agent writes it
/// to this file of the sandbox container at each start.
pub const RESOLVER_FILE: &str = "/etc/resolv.conf";
pub const SANDBOX_DNS: &str = "127.0.0.53";

/// The agent image is an image volume of both containers. The agent is the
/// first process of each container, and its first argument is the
/// container's name.
pub const AGENT_DIR: &str = "/opt/openshell-substrate";
pub const AGENT: &str = "/opt/openshell-substrate/agent";

/// Where each agent answers the wakeup probe of its container.
pub const PROBE_PATH: &str = "/healthz";
pub const SANDBOX_PROBE_PORT: u16 = 17902;
pub const SUPERVISOR_PROBE_PORT: u16 = 17901;

/// The stock supervisor image has its binary here.
pub const SUPERVISOR_BINARY: &str = "/openshell-supervisor";

/// The files of the supervisor, on its container's own filesystem: the
/// workload does not see them. The stock image lets each user write `/tmp`.
pub const SUPERVISOR_DIR: &str = "/tmp/openshell-supervisor";

/// The stock sandbox image is an image volume of the sandbox container.
pub const RUNTIME_DIR: &str = "/.openshell/runtime";
pub const SANDBOX_BINARY: &str = "/.openshell/runtime/openshell-sandbox";

/// The files of openshell-sandbox, for the workload's identity only.
pub const SANDBOX_DIR: &str = "/.openshell/channel/sandbox";

/// Where openshell-sandbox puts the supervisor's CA for the workload.
pub const SUPERVISOR_CA_DIR: &str = "/run/openshell-supervisor-ca";

/// The uid of this actor, from Substrate, in each container.
pub const IDENTITY_DIR: &str = "/run/ate";
pub const ACTOR_UID_FILE: &str = "actor-uid";

/// The workload's working directory and home in an image with no
/// `WORKDIR`: OpenShell's default.
pub const WORKDIR: &str = openshell_core::driver_mounts::DEFAULT_WORKSPACE_ROOT;

/// The workload's uid and gid: OpenShell's default. The driver cannot read
/// the users of an image.
pub const WORKLOAD_UID: u32 = openshell_core::sandbox_env::DEFAULT_SANDBOX_UID;
pub const WORKLOAD_GID: u32 = openshell_core::sandbox_env::DEFAULT_SANDBOX_GID;
