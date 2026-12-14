// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The opens in progress and the spliced pairs of each route, and the rule
//! that closes pairs on the driver's terms. One lock holds all of it, so a
//! pair is installed and swept under the same lock.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

use tokio::sync::oneshot;

use crate::api::{Term, Terms};

/// Why a pair closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    Client,
    Member,
    /// The driver named a greater epoch for the route, in a reply or in
    /// the grant of a later open.
    Term,
    /// The driver reported the route as gone.
    Retired,
    Shutdown,
    Error,
}

impl By {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Member => "member",
            Self::Term => "term",
            Self::Retired => "retired",
            Self::Shutdown => "shutdown",
            Self::Error => "error",
        }
    }
}

#[derive(Default)]
pub struct Table {
    routes: HashMap<String, Route>,
    /// The opens in progress of each client certificate, by its hash.
    leaves: HashMap<String, usize>,
    /// Boot and revision of the last reply that was applied.
    last: Option<(String, u64)>,
    closing: bool,
    /// A control for a test: a greater epoch closes no pair.
    #[cfg(feature = "test-control")]
    keep_older_pairs: bool,
}

/// A route is here while it has an open in progress or a pair.
#[derive(Default)]
struct Route {
    opening: usize,
    /// The greatest epoch that a reply or a grant named for the route.
    epoch: Option<u64>,
    /// A reply said that the route is gone. It gets no pair after that.
    gone: bool,
    /// By connection number.
    pairs: HashMap<u64, Pair>,
}

struct Pair {
    epoch: u64,
    close: oneshot::Sender<By>,
    /// A greater epoch did not close the pair, and a record names it.
    #[cfg(feature = "test-control")]
    kept: bool,
}

/// A pair that a greater epoch did not close: the control
/// `keep_older_pairs` is on.
#[cfg(feature = "test-control")]
#[derive(Debug, PartialEq, Eq)]
pub struct Kept {
    pub conn: u64,
    pub route: String,
    pub pair_epoch: u64,
    /// The greater epoch.
    pub epoch: u64,
}

/// What `install` gives for the pair of a connection.
#[derive(Debug)]
pub struct Placed {
    /// Gets the reason when the table closes the pair.
    pub closed: oneshot::Receiver<By>,
    /// The older pairs of the route that stay open: the control
    /// `keep_older_pairs` is on.
    #[cfg(feature = "test-control")]
    pub kept: Vec<Kept>,
}

/// The code that waits for the close of a pair reads a `Placed` as its
/// receiver.
impl Deref for Placed {
    type Target = oneshot::Receiver<By>;

    fn deref(&self) -> &Self::Target {
        &self.closed
    }
}

impl DerefMut for Placed {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.closed
    }
}

/// What one reply of the driver did.
pub struct Swept {
    /// Boot or revision differ from the reply before.
    pub changed: bool,
    pub closed: usize,
    /// The older pairs that stay open: the control `keep_older_pairs` is
    /// on.
    #[cfg(feature = "test-control")]
    pub kept: Vec<Kept>,
}

#[cfg(feature = "test-control")]
impl Route {
    /// For the control `keep_older_pairs`: a record of each pair with an
    /// epoch lower than `epoch`. The pairs stay open. A pair gets one
    /// record, at the first epoch that closes it with the control off.
    fn keep_older(&mut self, name: &str, epoch: u64) -> Vec<Kept> {
        let older = self.pairs.iter_mut();
        let older = older.filter(|(_, pair)| pair.epoch < epoch && !pair.kept);
        let kept = older.map(|(conn, pair)| {
            pair.kept = true;
            Kept {
                conn: *conn,
                route: name.to_string(),
                pair_epoch: pair.epoch,
                epoch,
            }
        });
        let mut kept: Vec<Kept> = kept.collect();
        kept.sort_by_key(|kept| kept.conn);
        kept
    }
}

impl Table {
    /// A table with the control `keep_older_pairs` on or off.
    #[cfg(feature = "test-control")]
    pub fn new(keep_older_pairs: bool) -> Self {
        Self {
            keep_older_pairs,
            ..Self::default()
        }
    }

    /// Counts one more open in progress for the client certificate `leaf`,
    /// unless it has `limit`.
    pub fn begin_leaf(&mut self, leaf: &str, limit: usize) -> bool {
        if self
            .leaves
            .get(leaf)
            .is_some_and(|opening| *opening >= limit)
        {
            return false;
        }
        *self.leaves.entry(leaf.to_string()).or_default() += 1;
        true
    }

    pub fn end_leaf(&mut self, leaf: &str) {
        if let Some(opening) = self.leaves.get_mut(leaf) {
            *opening = opening.saturating_sub(1);
            if *opening == 0 {
                self.leaves.remove(leaf);
            }
        }
    }

    /// Counts one more open in progress for `route`. Until it ends, the
    /// route is in use, and the table keeps what the replies said about it.
    pub fn begin(&mut self, route: &str) {
        self.routes.entry(route.to_string()).or_default().opening += 1;
    }

    pub fn end(&mut self, route: &str) {
        if let Some(entry) = self.routes.get_mut(route) {
            entry.opening = entry.opening.saturating_sub(1);
        }
        self.prune(route);
    }

    /// Installs the pair of connection `conn`, admitted at `epoch`. The
    /// receiver gets the reason when the table closes the pair. The pair is
    /// refused when a reply said that the route is gone or named a greater
    /// epoch. A grant with a greater epoch than the pairs of the route says
    /// that the owner changed, so it closes them. With the control
    /// `keep_older_pairs` of a test build they stay open.
    pub fn install(&mut self, route: &str, conn: u64, epoch: u64) -> Result<Placed, By> {
        if self.closing {
            return Err(By::Shutdown);
        }
        let entry = self.routes.entry(route.to_string()).or_default();
        let refused = if entry.gone {
            Some(By::Retired)
        } else if entry.epoch.is_some_and(|known| known > epoch) {
            Some(By::Term)
        } else {
            None
        };
        if let Some(by) = refused {
            self.prune(route);
            return Err(by);
        }
        entry.epoch = Some(epoch);
        let older = entry.pairs.iter().filter(|(_, pair)| pair.epoch < epoch);
        let older: Vec<u64> = older.map(|(conn, _)| *conn).collect();
        #[cfg(feature = "test-control")]
        let (older, kept) = if self.keep_older_pairs {
            (Vec::new(), entry.keep_older(route, epoch))
        } else {
            (older, Vec::new())
        };
        for conn in older {
            if let Some(pair) = entry.pairs.remove(&conn) {
                let _ = pair.close.send(By::Term);
            }
        }
        let (close, closed) = oneshot::channel();
        let pair = Pair {
            epoch,
            close,
            #[cfg(feature = "test-control")]
            kept: false,
        };
        entry.pairs.insert(conn, pair);
        Ok(Placed {
            closed,
            #[cfg(feature = "test-control")]
            kept,
        })
    }

    pub fn remove(&mut self, route: &str, conn: u64) {
        if let Some(entry) = self.routes.get_mut(route) {
            entry.pairs.remove(&conn);
        }
        self.prune(route);
    }

    /// The routes that the front asks the driver about: each one with an
    /// open in progress or a pair. An open is in the list from its preface.
    /// So a reply that comes before the pair of the open is installed, and
    /// says that the route is gone or names a greater epoch, makes `install`
    /// refuse the pair. A route that retires after the last reply before
    /// the install still gets a pair, and the pair stays until the next
    /// good reply.
    pub fn in_use(&self) -> Vec<String> {
        let in_use = self
            .routes
            .iter()
            .filter(|(_, route)| route.opening > 0 || !route.pairs.is_empty());
        in_use.map(|(name, _)| name.clone()).collect()
    }

    /// Applies one reply. `None`: the reply is older than the last one of
    /// the same boot, and nothing was done.
    pub fn sweep(&mut self, terms: &Terms) -> Option<Swept> {
        let now = (terms.boot.clone(), terms.revision);
        if let Some((boot, revision)) = &self.last
            && *boot == terms.boot
            && terms.revision < *revision
        {
            return None;
        }
        let changed = self.last.as_ref() != Some(&now);
        self.last = Some(now);
        let mut closed = 0;
        #[cfg(feature = "test-control")]
        let mut kept = Vec::new();
        for (name, term) in &terms.routes {
            let Some(route) = self.routes.get_mut(name) else {
                continue;
            };
            let (by, stale): (By, Vec<u64>) = match term {
                Term::Gone => {
                    route.gone = true;
                    (By::Retired, route.pairs.keys().copied().collect())
                }
                Term::Live { epoch: Some(epoch) } => {
                    route.epoch = route.epoch.max(Some(*epoch));
                    let older = route.pairs.iter().filter(|(_, pair)| pair.epoch < *epoch);
                    let older: Vec<u64> = older.map(|(conn, _)| *conn).collect();
                    #[cfg(feature = "test-control")]
                    let older = if self.keep_older_pairs {
                        kept.extend(route.keep_older(name, *epoch));
                        Vec::new()
                    } else {
                        older
                    };
                    (By::Term, older)
                }
                Term::Live { epoch: None } | Term::Other => continue,
            };
            for conn in stale {
                if let Some(pair) = route.pairs.remove(&conn) {
                    let _ = pair.close.send(by);
                    closed += 1;
                }
            }
            self.prune(name);
        }
        #[cfg(feature = "test-control")]
        kept.sort_by_key(|kept: &Kept| kept.conn);
        Some(Swept {
            changed,
            closed,
            #[cfg(feature = "test-control")]
            kept,
        })
    }

    /// Closes each pair and refuses each later one.
    pub fn close_all(&mut self) -> usize {
        self.closing = true;
        let mut closed = 0;
        for route in self.routes.values_mut() {
            for (_, pair) in route.pairs.drain() {
                let _ = pair.close.send(By::Shutdown);
                closed += 1;
            }
        }
        closed
    }

    fn prune(&mut self, route: &str) {
        if let Some(entry) = self.routes.get(route)
            && entry.opening == 0
            && entry.pairs.is_empty()
        {
            self.routes.remove(route);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(boot: &str, revision: u64, routes: &[(&str, Term)]) -> Terms {
        let routes = routes.iter().map(|(name, term)| {
            let term = match term {
                Term::Live { epoch } => Term::Live { epoch: *epoch },
                Term::Gone => Term::Gone,
                Term::Other => Term::Other,
            };
            ((*name).to_string(), term)
        });
        Terms {
            boot: boot.to_string(),
            revision,
            routes: routes.collect(),
        }
    }

    fn live(epoch: u64) -> Term {
        Term::Live { epoch: Some(epoch) }
    }

    #[test]
    fn a_greater_epoch_closes_each_older_pair_of_the_route() {
        let mut table = Table::default();
        let mut old_a = table.install("route-a", 1, 5).unwrap();
        let mut old_b = table.install("route-a", 2, 5).unwrap();
        let mut other = table.install("route-b", 3, 5).unwrap();
        let swept = table
            .sweep(&terms("boot", 1, &[("route-a", live(6))]))
            .unwrap();
        assert_eq!(swept.closed, 2);
        assert_eq!(old_a.try_recv(), Ok(By::Term));
        assert_eq!(old_b.try_recv(), Ok(By::Term));
        assert!(other.try_recv().is_err());
    }

    #[test]
    fn a_grant_with_a_greater_epoch_closes_each_older_pair_of_the_route() {
        let mut table = Table::default();
        let mut old_a = table.install("route-a", 1, 5).unwrap();
        let mut old_b = table.install("route-a", 2, 5).unwrap();
        let mut other = table.install("route-b", 3, 5).unwrap();
        let mut new = table.install("route-a", 4, 6).unwrap();
        assert_eq!(old_a.try_recv(), Ok(By::Term));
        assert_eq!(old_b.try_recv(), Ok(By::Term));
        assert!(new.try_recv().is_err());
        assert!(other.try_recv().is_err());
        // The route has the epoch of the grant now.
        assert_eq!(table.install("route-a", 5, 5).unwrap_err(), By::Term);
        let mut same = table.install("route-a", 6, 6).unwrap();
        assert!(new.try_recv().is_err());
        assert!(same.try_recv().is_err());
    }

    #[test]
    fn gone_closes_each_pair_of_the_route() {
        let mut table = Table::default();
        let mut a = table.install("route-a", 1, 5).unwrap();
        let mut b = table.install("route-a", 2, 5).unwrap();
        let swept = table
            .sweep(&terms("boot", 1, &[("route-a", Term::Gone)]))
            .unwrap();
        assert_eq!(swept.closed, 2);
        assert_eq!(a.try_recv(), Ok(By::Retired));
        assert_eq!(b.try_recv(), Ok(By::Retired));
        assert!(table.in_use().is_empty());
    }

    #[test]
    fn a_route_that_is_gone_gets_no_pair_while_an_open_is_in_progress() {
        let mut table = Table::default();
        let mut first = table.install("route-a", 1, 5).unwrap();
        // This open has its grant. Its member did not answer yet.
        table.begin("route-a");
        table
            .sweep(&terms("boot", 1, &[("route-a", Term::Gone)]))
            .unwrap();
        assert_eq!(first.try_recv(), Ok(By::Retired));
        // A later reply cannot bring the route back.
        table
            .sweep(&terms("boot", 2, &[("route-a", live(9))]))
            .unwrap();
        assert_eq!(table.install("route-a", 2, 5).unwrap_err(), By::Retired);
        assert_eq!(table.install("route-a", 3, 9).unwrap_err(), By::Retired);
        // The table forgets the route with its last open.
        table.end("route-a");
        assert!(table.install("route-a", 4, 5).is_ok());
    }

    #[test]
    fn other_replies_close_nothing() {
        let mut table = Table::default();
        let mut pair = table.install("route-a", 1, 5).unwrap();
        for term in [live(5), live(4), Term::Live { epoch: None }, Term::Other] {
            let swept = table
                .sweep(&terms("boot", 1, &[("route-a", term)]))
                .unwrap();
            assert_eq!(swept.closed, 0);
        }
        // The reply does not name the route.
        assert_eq!(table.sweep(&terms("boot", 2, &[])).unwrap().closed, 0);
        assert!(pair.try_recv().is_err());
        assert_eq!(table.in_use(), ["route-a"]);
    }

    #[test]
    fn a_lower_revision_of_the_same_boot_is_ignored() {
        let mut table = Table::default();
        let mut pair = table.install("route-a", 1, 5).unwrap();
        assert!(table.sweep(&terms("boot", 7, &[])).unwrap().changed);
        assert!(!table.sweep(&terms("boot", 7, &[])).unwrap().changed);
        assert!(
            table
                .sweep(&terms("boot", 6, &[("route-a", Term::Gone)]))
                .is_none()
        );
        assert!(pair.try_recv().is_err());
        // A new boot starts its revisions again.
        let swept = table
            .sweep(&terms("next", 1, &[("route-a", Term::Gone)]))
            .unwrap();
        assert!(swept.changed);
        assert_eq!(pair.try_recv(), Ok(By::Retired));
    }

    #[test]
    fn a_pair_older_than_a_swept_epoch_is_not_installed() {
        let mut table = Table::default();
        // The open that is in progress keeps the route, and so its epoch.
        table.begin("route-a");
        let mut first = table.install("route-a", 1, 5).unwrap();
        table
            .sweep(&terms("boot", 1, &[("route-a", live(6))]))
            .unwrap();
        assert_eq!(first.try_recv(), Ok(By::Term));
        assert_eq!(table.install("route-a", 2, 5).unwrap_err(), By::Term);
        assert!(table.install("route-a", 3, 6).is_ok());
    }

    #[test]
    fn a_route_is_in_use_from_its_first_open_to_the_end_of_its_last_pair() {
        let mut table = Table::default();
        table.begin("route-a");
        assert_eq!(table.in_use(), ["route-a"]);
        let _pair = table.install("route-a", 1, 5).unwrap();
        table.end("route-a");
        assert_eq!(table.in_use(), ["route-a"]);
        table.remove("route-a", 1);
        assert!(table.in_use().is_empty());
        // An open that got no pair.
        table.begin("route-b");
        table.end("route-b");
        assert!(table.in_use().is_empty());
    }

    #[test]
    fn a_client_certificate_has_a_limit_of_opens_in_progress() {
        let mut table = Table::default();
        assert!(table.begin_leaf("leaf-a", 2));
        assert!(table.begin_leaf("leaf-a", 2));
        assert!(!table.begin_leaf("leaf-a", 2));
        assert!(table.begin_leaf("leaf-b", 2));
        table.end_leaf("leaf-a");
        assert!(table.begin_leaf("leaf-a", 2));
    }

    #[test]
    fn shutdown_closes_each_pair_and_refuses_the_next() {
        let mut table = Table::default();
        let mut pair = table.install("route-a", 1, 5).unwrap();
        assert_eq!(table.close_all(), 1);
        assert_eq!(pair.try_recv(), Ok(By::Shutdown));
        assert_eq!(table.install("route-a", 2, 5).unwrap_err(), By::Shutdown);
    }

    /// The control of a build with the feature `test-control`.
    #[cfg(feature = "test-control")]
    mod control {
        use super::*;

        /// The pair is in the table with its sender: no reason came, and the
        /// sender was not dropped.
        const OPEN: Result<By, oneshot::error::TryRecvError> =
            Err(oneshot::error::TryRecvError::Empty);

        fn kept(conn: u64, pair_epoch: u64, epoch: u64) -> Kept {
            Kept {
                conn,
                route: "route-a".to_string(),
                pair_epoch,
                epoch,
            }
        }

        #[test]
        fn the_control_keeps_the_older_pairs_at_a_reply_with_a_greater_epoch() {
            let mut table = Table::new(true);
            let mut old = table.install("route-a", 1, 5).unwrap();
            let swept = table
                .sweep(&terms("boot", 1, &[("route-a", live(6))]))
                .unwrap();
            assert_eq!(swept.closed, 0);
            assert_eq!(swept.kept, [kept(1, 5, 6)]);
            assert_eq!(old.try_recv(), OPEN);
            assert_eq!(table.in_use(), ["route-a"]);
            // A pair has one record.
            let again = table
                .sweep(&terms("boot", 2, &[("route-a", live(7))]))
                .unwrap();
            assert_eq!(again.closed, 0);
            assert!(again.kept.is_empty());
            assert_eq!(old.try_recv(), OPEN);
        }

        #[test]
        fn the_control_keeps_the_older_pairs_at_a_grant_with_a_greater_epoch() {
            let mut table = Table::new(true);
            let mut old = table.install("route-a", 1, 5).unwrap();
            assert!(old.kept.is_empty());
            let mut new = table.install("route-a", 2, 6).unwrap();
            assert_eq!(new.kept, [kept(1, 5, 6)]);
            assert_eq!(old.try_recv(), OPEN);
            assert_eq!(new.try_recv(), OPEN);
            // A pair has one record.
            let mut same = table.install("route-a", 3, 6).unwrap();
            assert!(same.kept.is_empty());
            // The three pairs are in the table.
            assert_eq!(table.close_all(), 3);
            for pair in [&mut old, &mut new, &mut same] {
                assert_eq!(pair.try_recv(), Ok(By::Shutdown));
            }
        }

        #[test]
        fn the_control_still_refuses_a_pair_with_an_epoch_lower_than_the_known_one() {
            let mut table = Table::new(true);
            let _old = table.install("route-a", 1, 5).unwrap();
            // The epoch of a grant.
            let _new = table.install("route-a", 2, 6).unwrap();
            assert_eq!(table.install("route-a", 3, 5).unwrap_err(), By::Term);
            // The epoch of a reply.
            table
                .sweep(&terms("boot", 1, &[("route-a", live(7))]))
                .unwrap();
            assert_eq!(table.install("route-a", 4, 6).unwrap_err(), By::Term);
            assert!(table.install("route-a", 5, 7).is_ok());
        }

        #[test]
        fn the_control_does_not_keep_the_pairs_of_a_route_that_is_gone() {
            let mut table = Table::new(true);
            let mut old = table.install("route-a", 1, 5).unwrap();
            let mut new = table.install("route-a", 2, 6).unwrap();
            // The open in progress keeps the route in the table.
            table.begin("route-a");
            let swept = table
                .sweep(&terms("boot", 1, &[("route-a", Term::Gone)]))
                .unwrap();
            assert_eq!(swept.closed, 2);
            assert!(swept.kept.is_empty());
            assert_eq!(old.try_recv(), Ok(By::Retired));
            assert_eq!(new.try_recv(), Ok(By::Retired));
            assert_eq!(table.install("route-a", 3, 6).unwrap_err(), By::Retired);
        }

        #[test]
        fn with_the_control_off_no_record_names_a_pair() {
            let mut table = Table::new(false);
            let mut old = table.install("route-a", 1, 5).unwrap();
            let mut new = table.install("route-a", 2, 6).unwrap();
            assert!(new.kept.is_empty());
            assert_eq!(old.try_recv(), Ok(By::Term));
            let swept = table
                .sweep(&terms("boot", 1, &[("route-a", live(7))]))
                .unwrap();
            assert_eq!(swept.closed, 1);
            assert!(swept.kept.is_empty());
            assert_eq!(new.try_recv(), Ok(By::Term));
        }
    }
}
