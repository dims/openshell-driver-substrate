// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::process::ExitCode;

use agent::args::{Args, USAGE};

fn main() -> ExitCode {
    let args = match Args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("agent: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let Err(e) = agent::run::run(args);
    eprintln!("agent: {e}");
    ExitCode::FAILURE
}
