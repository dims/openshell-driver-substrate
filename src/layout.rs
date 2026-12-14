// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Paths, ports and addresses inside the actor. The agent gets each of them
//! from the driver, in its arguments or in a manifest, so no image has a
//! copy.

use std::net::{Ipv4Addr, SocketAddrV4};

/// Every Substrate actor has this address (`internal/ateworker/actornet`).
/// The relay of the agent listens on it and the sandbox dials it for its
/// supervisor: OpenShell refuses a boundary listener on loopback.
pub const CONTROL_ADDRESS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(169, 254, 17, 2), 17777);

/// Substrate's resolver in every actor (`ActorVethGateway` in
/// `internal/ateworker/actornet`). The agent asks it for the driver's address.
pub const ACTOR_DNS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(169, 254, 17, 1), 53);

/// The workload's resolver is the sandbox's DNS relay. The agent writes it
/// to this file of the sandbox container at each start.
pub const RESOLVER_FILE: &str = "/etc/resolv.conf";
pub const SANDBOX_DNS: &str = "127.0.0.53";

/// The agent image is an image volume of the container. The agent is the
/// first process of the container, and its first argument is the
/// container's name.
pub const AGENT_DIR: &str = "/opt/openshell-substrate";
pub const AGENT: &str = "/opt/openshell-substrate/agent";

/// Where the agent answers the wakeup probe of its container.
pub const PROBE_PATH: &str = "/healthz";
pub const SANDBOX_PROBE_PORT: u16 = 17902;

/// OpenShell's own directory in a container. The Landlock rules that
/// openshell-sandbox needs for each workload leave it out, with all in it.
pub const OPENSHELL_DIR: &str = "/.openshell";

/// The stock sandbox image is an image volume of the sandbox container.
pub const RUNTIME_DIR: &str = "/.openshell/runtime";
pub const SANDBOX_BINARY: &str = "/.openshell/runtime/openshell-sandbox";

/// The files of openshell-sandbox, for the workload's identity only. The
/// agent makes the directory at each boot in `/dev/shm`, and it refuses a
/// start when that is not in a tmpfs that is not the file system of `/`:
/// a snapshot of the root file system has no file of such a tmpfs. The
/// name is the driver's, so no other program makes it.
pub const SANDBOX_DIR: &str = "/dev/shm/openshell-substrate";

/// Where openshell-sandbox puts the supervisor's CA for the workload.
pub const SUPERVISOR_CA_DIR: &str = "/run/openshell-supervisor-ca";

/// The uid of this actor and the CA of Substrate's egress, from Substrate,
/// in each container.
pub const IDENTITY_DIR: &str = "/run/ate";
pub const ACTOR_UID_FILE: &str = "actor-uid";
pub const EGRESS_CA_FILE: &str = "egress-ca.pem";

/// The workload's working directory and home in an image with no
/// `WORKDIR`: OpenShell's default.
pub const WORKDIR: &str = openshell_core::driver_mounts::DEFAULT_WORKSPACE_ROOT;
