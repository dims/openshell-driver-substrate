// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! One order for the calls that change an actor. A create, a start, a stop
//! and a delete of one name run one at a time. A call that waits is no
//! failure. The calls that wait go on in the order in which they began to
//! wait. A call has no place before it waits, so `try_take` can have the
//! turn before it. A call that ends while it waits loses its place. A
//! question or a report of an agent, a question of the front, a get and a
//! list take no turn.
//!
//! A turn orders the calls of this process only. A call that Substrate has
//! can end after the turn of its caller: each guard of a call stays.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use tokio::sync::OwnedMutexGuard;

#[derive(Default)]
pub(crate) struct Order {
    /// By actor name. A name is here while a call has its turn or waits
    /// for it.
    names: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

/// The turn of a call. The next call of the name goes on at its drop.
pub(crate) type Turn = OwnedMutexGuard<()>;

impl Order {
    fn of(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut names = self.names.lock().unwrap_or_else(PoisonError::into_inner);
        names.retain(|_, turn| turn.strong_count() > 0);
        if let Some(turn) = names.get(name).and_then(Weak::upgrade) {
            return turn;
        }
        let turn = Arc::new(tokio::sync::Mutex::new(()));
        names.insert(name.to_string(), Arc::downgrade(&turn));
        turn
    }

    /// The turn of a call of the actor `name`, after each call of it that
    /// waits already.
    pub(crate) async fn take(&self, name: &str) -> Turn {
        self.of(name).lock_owned().await
    }

    /// The turn of the actor `name`, when no call has it or waits for it.
    pub(crate) fn try_take(&self, name: &str) -> Option<Turn> {
        self.of(name).try_lock_owned().ok()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_name_has_one_turn_and_is_gone_when_no_call_has_it() {
        let order = Order::default();
        let first = order.take("s1").await;
        assert!(order.try_take("s1").is_none());
        // Another name has its own turn.
        drop(order.try_take("s2").unwrap());

        let second = order.take("s1");
        tokio::pin!(second);
        let wait = Duration::from_secs(1);
        assert!(tokio::time::timeout(wait, &mut second).await.is_err());
        // The call that waits is next.
        drop(first);
        assert!(order.try_take("s1").is_none());
        drop(second.await);
        drop(order.try_take("s1").unwrap());

        order.of("s3");
        let names = order.names.lock().unwrap();
        assert_eq!(names.keys().collect::<Vec<_>>(), ["s3"]);
    }
}
