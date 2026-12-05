// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The gate: what the wakeup probe gets. Substrate asks the probe of a
//! container at each wakeup of the actor, again and again until the first
//! 200, and `ResumeActor` returns only after it. So a request after a 200 is
//! the start of the next wakeup.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    /// A wakeup is under way. The agent asks the driver, and the probe gets 503.
    Checking,
    /// The container runs what the driver holds. The next request gets 200.
    Ready,
    /// The wakeup is over.
    Idle,
}

pub struct Gate {
    state: Mutex<State>,
    wakeup: Condvar,
}

impl Default for Gate {
    /// The first start of the process is a wakeup.
    fn default() -> Self {
        Self {
            state: Mutex::new(State::Checking),
            wakeup: Condvar::new(),
        }
    }
}

impl Gate {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("no holder of the state panics")
    }

    /// One request of the probe. True is 200.
    pub fn probe(&self) -> bool {
        let mut state = self.state();
        match *state {
            State::Checking => false,
            State::Ready => {
                *state = State::Idle;
                true
            }
            State::Idle => {
                *state = State::Checking;
                self.wakeup.notify_all();
                false
            }
        }
    }

    pub fn checking(&self) -> bool {
        *self.state() == State::Checking
    }

    /// The driver said that the container runs what it holds.
    pub fn open(&self) {
        *self.state() = State::Ready;
    }

    /// Return at the next wakeup, or after `limit`.
    pub fn wait(&self, limit: Duration) {
        let _ = self
            .wakeup
            .wait_timeout_while(self.state(), limit, |state| *state != State::Checking)
            .expect("no holder of the state panics");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;

    #[test]
    fn one_wakeup_gets_one_200_and_the_next_request_starts_a_wakeup() {
        let gate = Gate::default();
        assert!(gate.checking());
        assert!(!gate.probe());
        assert!(!gate.probe());
        gate.open();
        assert!(!gate.checking());
        assert!(gate.probe());
        assert!(!gate.checking());

        assert!(!gate.probe());
        assert!(gate.checking());
        assert!(!gate.probe());
        gate.open();
        assert!(gate.probe());
    }

    #[test]
    fn a_wait_ends_at_a_wakeup() {
        let gate = Arc::new(Gate::default());
        gate.open();
        assert!(gate.probe());

        let begin = Instant::now();
        gate.wait(Duration::from_millis(20));
        assert!(begin.elapsed() >= Duration::from_millis(20));
        assert!(!gate.checking());

        let probe = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.probe())
        };
        // Much longer than the test: the wait ends on the probe's request.
        let begin = Instant::now();
        gate.wait(Duration::from_secs(10));
        assert!(gate.checking());
        assert!(!probe.join().unwrap());
        // A wakeup is under way: the wait returns at once.
        gate.wait(Duration::from_secs(10));
        assert!(begin.elapsed() < Duration::from_secs(5));
    }
}
