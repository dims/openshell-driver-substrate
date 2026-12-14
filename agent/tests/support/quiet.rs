// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The wait of a test for a sender that sends no more. The tests of the
//! library and the tests of the binary have this file.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Longer than the time between two questions of an agent with no part.
pub const QUIET: Duration = Duration::from_millis(1500);

/// Gives `each` every item that comes on `items`, until none comes for a
/// whole `QUIET`. It is an error when that time does not come in `limit`,
/// and when the sender is gone: nothing says then that it sent no more.
pub fn quiet<T>(
    items: &Receiver<T>,
    limit: Duration,
    mut each: impl FnMut(T),
) -> Result<(), &'static str> {
    let deadline = Instant::now() + limit;
    loop {
        // A wait that the limit ends is no whole time with no item.
        if deadline.saturating_duration_since(Instant::now()) < QUIET {
            return Err("the sender does not stop in the limit");
        }
        match items.recv_timeout(QUIET) {
            Ok(item) => each(item),
            Err(RecvTimeoutError::Timeout) => return Ok(()),
            Err(RecvTimeoutError::Disconnected) => return Err("the sender is gone"),
        }
    }
}
