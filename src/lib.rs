// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Agent Substrate compute driver for OpenShell.
//!
//! Maps OpenShell's `ComputeDriver` gRPC contract onto Substrate's
//! `ateapi.Control`: an OpenShell sandbox is a Substrate `Actor`, created
//! against a content-addressed, auto-synthesized `ActorTemplate` (see
//! `template.rs`). `create`/`start` -> `CreateActor`+`ResumeActor`, `stop` ->
//! `SuspendActor`, `delete` -> `DeleteActor`. The driver runs as its own
//! out-of-process binary (`main.rs`) speaking the same `ComputeDriverServer`
//! protocol as OpenShell's in-tree Docker/Podman/Kubernetes drivers, so
//! wiring it in is gateway configuration, not a source change.

use std::collections::BTreeMap;

pub use driver::SubstrateComputeDriver;
pub use substrate::{ActorReader, ActorWriter, ApiConfig, ApiControl};

/// Generated tonic client for Substrate's `ateapi.Control` service.
/// `build.rs` compiles it from the proto at the commit in `substrate.rev`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    unused_qualifications,
    missing_docs
)]
pub mod ateapi {
    tonic::include_proto!("substrate.ateapi.v1");
}

pub mod bundle;
mod conditions;
pub mod config;
pub mod configfile;
mod driver;
#[cfg(test)]
mod fake;
pub mod fragment;
mod jwt;
pub mod launch;
pub mod layout;
mod lifecycle;
pub mod limits;
pub mod registry;
pub mod shape;
pub mod substrate;
pub mod template;
mod watch;

/// Static configuration for the Substrate driver, populated from CLI
/// flags / env vars in `main.rs`.
#[derive(Debug, Clone)]
pub struct SubstrateComputeConfig {
    /// Substrate atespace every Actor and ActorTemplate is created in.
    /// A single shared atespace is enough for a first-class driver: the
    /// `ComputeDriver` trait only carries workspace identity on
    /// `create_sandbox`, not on get/stop/start/delete, so a per-workspace
    /// atespace can't be resolved for those calls anyway.
    pub atespace: String,
    /// Labels every synthesized `ActorTemplate` selects its workers by. The
    /// pool they pick decides the sandbox class; the harness pool carries
    /// `workload=openshell-microvm`.
    pub worker_selector: BTreeMap<String, String>,
    /// Resource limits for a template whose sandbox spec names none.
    pub default_cpu_millicores: i64,
    pub default_memory_bytes: i64,
    /// How long to wait for a synthesized `ActorTemplate` to reach a
    /// golden snapshot before giving up.
    pub template_ready_timeout_secs: u64,
    /// The ActorTemplate fragment from the configuration file: the
    /// containers, volumes, resources and snapshot config every sandbox
    /// gets.
    pub template_fragment: template::Fragment,
    /// Egress rules every sandbox's actor gets before its first resume.
    pub egress_rules: Vec<ateapi::EgressRule>,
    /// The gateway the supervisors dial, put into every bundle.
    pub gateway: launch::Gateway,
    /// The image of a sandbox whose spec names none, pinned by digest. Empty
    /// means there is no default and such a create is rejected.
    pub default_image: String,
}

impl Default for SubstrateComputeConfig {
    fn default() -> Self {
        Self {
            atespace: String::from("default"),
            worker_selector: BTreeMap::from([(
                String::from("workload"),
                String::from("openshell-microvm"),
            )]),
            default_cpu_millicores: 1000,
            default_memory_bytes: 1 << 30,
            template_ready_timeout_secs: 180,
            template_fragment: template::Fragment::default(),
            egress_rules: Vec::new(),
            gateway: launch::Gateway::default(),
            default_image: String::new(),
        }
    }
}
