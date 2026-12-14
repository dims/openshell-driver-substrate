// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Agent Substrate compute driver for OpenShell.
//!
//! Maps OpenShell's `ComputeDriver` gRPC contract onto Substrate's
//! `ateapi.Control`: an OpenShell sandbox is a Substrate `Actor`, created
//! against a content-addressed, auto-synthesized `ActorTemplate` (see
//! `shape.rs`). `create`/`start` -> `CreateActor`+`ResumeActor`, `stop` ->
//! `SuspendActor`, `delete` -> `DeleteActor`. The driver runs linked into
//! OpenShell's gateway (`gateway/`), or as its own binary (`main.rs`) that
//! serves `ComputeDriverServer` over a socket to a stock gateway.

pub use driver::SubstrateComputeDriver;
pub use substrate::{ActorReader, ActorWriter, ApiControl};
pub use watch::Notices;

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

mod conditions;
pub mod config;
mod driver;
pub mod endpoint;
#[cfg(test)]
mod fake;
pub mod jwt;
pub mod keys;
pub mod layout;
pub mod leaf;
mod lifecycle;
pub mod limits;
pub mod plan;
pub mod registry;
pub mod shape;
pub mod startup;
pub mod substrate;
pub mod tickets;
mod watch;
