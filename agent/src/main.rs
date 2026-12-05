// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::process::ExitCode;

use agent::args::{Args, USAGE};
use wire::{KEY_ENV, SecretKey};

/// The arguments, and the key of this container from its environment.
fn start() -> Result<(Args, SecretKey), String> {
    let args = Args::parse(std::env::args().skip(1))?;
    let key = std::env::var(KEY_ENV)
        .map_err(|_| "the environment does not have it".to_string())
        .and_then(|digits| digits.parse())
        .map_err(|e| format!("{KEY_ENV}: {e}"))?;
    Ok((args, key))
}

fn main() -> ExitCode {
    let (args, key) = match start() {
        Ok(start) => start,
        Err(e) => {
            eprintln!("agent: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let Err(e) = agent::run::run(args, key);
    eprintln!("agent: {e}");
    ExitCode::FAILURE
}
