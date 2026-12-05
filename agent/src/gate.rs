// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The gate: what the wakeup probe gets. Substrate asks the probe of a
//! container at each wakeup of the actor, again and again until the first
//! 200, and `ResumeActor` returns only after it. A request makes the agent ask
//! the driver, and it gets 200 only when the driver's answer comes while it
//! waits. So a request that no wakeup sent leaves nothing for the next
//! wakeup. A question that fails waits for the next request.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

struct State {
    /// The agent asks the driver.
    checking: bool,
    /// The times the driver said that the container runs what it holds.
    opened: u64,
}

pub struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

impl Default for Gate {
    /// The first start of the process is a wakeup.
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                checking: true,
                opened: 0,
            }),
            changed: Condvar::new(),
        }
    }
}

impl Gate {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("no holder of the state panics")
    }

    /// One request of the probe. It waits for `open`, for `hold` at most.
    /// True is 200.
    pub fn probe(&self, hold: Duration) -> bool {
        let mut state = self.state();
        let before = state.opened;
        if !state.checking {
            state.checking = true;
            self.changed.notify_all();
        }
        let (state, _) = self
            .changed
            .wait_timeout_while(state, hold, |state| state.opened == before)
            .expect("no holder of the state panics");
        state.opened != before
    }

    pub fn checking(&self) -> bool {
        self.state().checking
    }

    /// The driver said that the container runs what it holds.
    pub fn open(&self) {
        let mut state = self.state();
        state.checking = false;
        state.opened += 1;
        self.changed.notify_all();
    }

    /// The question failed. The next request asks again.
    pub fn give_up(&self) {
        self.state().checking = false;
    }

    /// Return when a request of the probe came, or after `limit`.
    pub fn wait(&self, limit: Duration) {
        let _ = self
            .changed
            .wait_timeout_while(self.state(), limit, |state| !state.checking)
            .expect("no holder of the state panics");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;

    const SHORT: Duration = Duration::from_millis(20);
    /// Much longer than a test.
    const LONG: Duration = Duration::from_secs(10);

    #[test]
    fn a_request_gets_200_from_an_answer_that_comes_while_it_waits() {
        let gate = Arc::new(Gate::default());
        assert!(gate.checking());
        assert!(!gate.probe(SHORT));
        // No request waits: the answer leaves nothing for the next one.
        gate.open();
        assert!(!gate.checking());
        assert!(!gate.probe(SHORT));
        assert!(gate.checking());
        gate.open();

        let begin = Instant::now();
        let request = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.probe(LONG))
        };
        // The wait ends when the request waits.
        gate.wait(LONG);
        assert!(gate.checking());
        gate.open();
        assert!(request.join().unwrap());
        assert!(!gate.checking());
        assert!(begin.elapsed() < LONG / 2);
    }

    #[test]
    fn a_wait_ends_at_its_limit_when_no_request_comes() {
        let gate = Gate::default();
        // A wakeup is under way: the wait returns at once.
        let begin = Instant::now();
        gate.wait(LONG);
        assert!(begin.elapsed() < LONG / 2);

        gate.open();
        let begin = Instant::now();
        gate.wait(SHORT);
        assert!(begin.elapsed() >= SHORT);
        assert!(!gate.checking());

        // A question that fails opens nothing and is not asked again.
        assert!(!gate.probe(SHORT));
        assert!(gate.checking());
        gate.give_up();
        assert!(!gate.checking());
        assert!(!gate.probe(SHORT));
        assert!(gate.checking());
    }
}
