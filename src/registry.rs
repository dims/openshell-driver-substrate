// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver keeps about each sandbox: the gateway's name for it, the
//! workspace of its first start, and the launch of its current boot. One
//! file for each actor, written through to the disk before a call returns,
//! so a driver restart and a host crash keep them. No file holds a secret.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

/// The file of an actor.
#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    name: String,
    /// None before the first start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workdir: Option<String>,
    /// None before the first boot that asked for a launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch: Option<Launched>,
}

/// The launch of one boot of an actor: the instance in the supervisor pool
/// that the sandbox of the boot dials through the front. The launch of the
/// next boot takes its place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launched {
    pub sandbox_id: String,
    pub actor_uid: String,
    /// The generation of the launch (`plan::Launch`).
    pub generation: String,
    /// The route of the instance. A route is of one boot.
    pub route: String,
    /// SHA-256 of the DER client certificate that the driver signed for the
    /// agent of the boot, in hexadecimal digits.
    pub leaf_sha256: String,
    /// The key of that certificate, as the agent named it.
    pub tls_spki: String,
    pub workdir: String,
    pub state: LaunchState,
    /// Why the instance of the boot supervises no sandbox: a fixed text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// Substrate's name for the boot (`actor_activation_uid`), from the
    /// answer of the resume that made it. None in a record of an older
    /// driver, for a boot whose start got no such answer, and in a driver
    /// whose write of it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_uid: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchState {
    /// The driver wrote the record and the pool did not answer yet.
    Launching,
    /// The pool has the instance: the front admits the route.
    Launched,
    /// A stop of the actor is under way, or one ended with no result after
    /// calls that Substrate can have got. Only a stop or a start of the
    /// sandbox makes the launch `launched` again. No list of the actors
    /// does, and nothing does at the start of the driver: a list from
    /// before a suspend took effect can say RUNNING after the stop ended,
    /// the gateway can send again a stop that it kept, and the actor has
    /// the same uid when it runs again.
    Stopping,
    /// The boot is over and the route is withdrawn.
    Retired,
}

impl LaunchState {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Launching => "launching",
            Self::Launched => "launched",
            Self::Stopping => "stopping",
            Self::Retired => "retired",
        }
    }
}

/// The registry does not say what it holds: a thread ended in the middle of
/// a write.
#[derive(Debug, PartialEq, Eq)]
pub struct Unreadable;

pub struct Registry {
    dir: PathBuf,
    /// By actor.
    entries: Mutex<HashMap<String, Entry>>,
}

impl Registry {
    pub fn open(dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let mut entries = HashMap::new();
        for file in std::fs::read_dir(&dir)? {
            let path = file?.path();
            let Some(actor) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
            else {
                continue;
            };
            let entry: Entry = serde_json::from_slice(&std::fs::read(&path)?).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}: {e}", path.display()),
                )
            })?;
            entries.insert(actor.to_string(), entry);
        }
        Ok(Self {
            dir,
            entries: Mutex::new(entries),
        })
    }

    /// The gateway's name for the sandbox that `actor` runs. The file
    /// first, then the map, both under the lock: the map never holds what
    /// the disk does not.
    pub fn put(&self, actor: &str, name: &str) -> std::io::Result<()> {
        // A create writes here before Substrate checked the name.
        if Path::new(actor).file_name() != Some(OsStr::new(actor)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{actor:?} is not a file name"),
            ));
        }
        let mut entries = self.lock();
        let entry = match entries.get(actor) {
            Some(entry) if entry.name == name => return Ok(()),
            Some(entry) => Entry {
                name: name.to_string(),
                ..entry.clone()
            },
            None => Entry {
                name: name.to_string(),
                workdir: None,
                launch: None,
            },
        };
        write_through(&self.dir, actor, &entry)?;
        entries.insert(actor.to_string(), entry);
        Ok(())
    }

    /// The workspace of the sandbox that `actor` runs is `workdir` from its
    /// first start on. False when an earlier start had another one, and
    /// for an actor that runs no sandbox of this driver.
    pub fn keep_workdir(&self, actor: &str, workdir: &str) -> std::io::Result<bool> {
        let mut entries = self.lock();
        let Some(entry) = entries.get(actor) else {
            return Ok(false);
        };
        if let Some(first) = &entry.workdir {
            return Ok(first == workdir);
        }
        let entry = Entry {
            workdir: Some(workdir.to_string()),
            ..entry.clone()
        };
        write_through(&self.dir, actor, &entry)?;
        entries.insert(actor.to_string(), entry);
        Ok(true)
    }

    /// The launch of the current boot of `actor`.
    #[must_use]
    pub fn launch(&self, actor: &str) -> Option<Launched> {
        self.lock().get(actor).and_then(|e| e.launch.clone())
    }

    /// Each actor with a launch, and that launch.
    #[must_use]
    pub fn launches(&self) -> Vec<(String, Launched)> {
        self.lock()
            .iter()
            .filter_map(|(actor, entry)| Some((actor.clone(), entry.launch.clone()?)))
            .collect()
    }

    /// The actor whose current boot has `route`, and the launch of that
    /// boot. A route of an earlier boot is of no actor.
    pub fn by_route(&self, route: &str) -> Result<Option<(String, Launched)>, Unreadable> {
        let entries = self.entries.lock().map_err(|_| Unreadable)?;
        Ok(entries.iter().find_map(|(actor, entry)| {
            let launch = entry.launch.as_ref().filter(|l| l.route == route)?;
            Some((actor.clone(), launch.clone()))
        }))
    }

    /// `launch` is the launch of the current boot of `actor`, in the place
    /// of the one before, which this returns. An error for an actor that
    /// runs no sandbox of this driver.
    pub fn put_launch(&self, actor: &str, launch: Launched) -> std::io::Result<Option<Launched>> {
        let mut entries = self.lock();
        let Some(entry) = entries.get(actor) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("the driver has no sandbox for the actor {actor}"),
            ));
        };
        let before = entry.launch.clone();
        let entry = Entry {
            launch: Some(launch),
            ..entry.clone()
        };
        write_through(&self.dir, actor, &entry)?;
        entries.insert(actor.to_string(), entry);
        Ok(before)
    }

    /// Change the launch of `actor` to what `change` makes of it. `change`
    /// returns nothing for a launch that stays as it is. The launch after
    /// the change, and nothing when nothing changed.
    pub fn change_launch(
        &self,
        actor: &str,
        change: impl FnOnce(&Launched) -> Option<Launched>,
    ) -> std::io::Result<Option<Launched>> {
        let mut entries = self.lock();
        let Some(entry) = entries.get(actor) else {
            return Ok(None);
        };
        let Some(changed) = entry.launch.as_ref().and_then(change) else {
            return Ok(None);
        };
        let entry = Entry {
            launch: Some(changed.clone()),
            ..entry.clone()
        };
        write_through(&self.dir, actor, &entry)?;
        entries.insert(actor.to_string(), entry);
        Ok(Some(changed))
    }

    /// The launch of `actor` with `route` goes from a state of `from` to
    /// `to`. The launch after that, and nothing for another route or state.
    pub fn move_launch(
        &self,
        actor: &str,
        route: &str,
        from: &[LaunchState],
        to: LaunchState,
    ) -> std::io::Result<Option<Launched>> {
        self.change_launch(actor, |launch| {
            (launch.route == route && from.contains(&launch.state)).then(|| Launched {
                state: to,
                ..launch.clone()
            })
        })
    }

    /// The launch of `actor` with `uid`, `route` and `generation` names
    /// the activation `activation` of its boot, when it names none. The
    /// launch after that, and nothing for another launch and for one that
    /// names an activation.
    pub fn bind_activation(
        &self,
        actor: &str,
        uid: &str,
        route: &str,
        generation: &str,
        activation: &str,
    ) -> std::io::Result<Option<Launched>> {
        self.change_launch(actor, |launch| {
            let own =
                launch.actor_uid == uid && launch.route == route && launch.generation == generation;
            (own && launch.activation_uid.is_none()).then(|| Launched {
                activation_uid: Some(activation.to_string()),
                ..launch.clone()
            })
        })
    }

    /// True for an actor that runs a sandbox of this driver.
    #[must_use]
    pub fn holds(&self, actor: &str) -> bool {
        self.lock().contains_key(actor)
    }

    pub fn remove(&self, actor: &str) -> std::io::Result<()> {
        let mut entries = self.lock();
        if entries.contains_key(actor) {
            remove_through(&self.dir, actor)?;
            entries.remove(actor);
        }
        Ok(())
    }

    /// Remove every entry whose actor is not in `live`; the actors removed,
    /// each with the launch that it had.
    pub fn sweep(
        &self,
        live: &HashSet<String>,
    ) -> std::io::Result<Vec<(String, Option<Launched>)>> {
        let mut entries = self.lock();
        let gone: Vec<String> = entries
            .keys()
            .filter(|actor| !live.contains(*actor))
            .cloned()
            .collect();
        let mut removed = Vec::new();
        for actor in gone {
            remove_through(&self.dir, &actor)?;
            let launch = entries.remove(&actor).and_then(|entry| entry.launch);
            removed.push((actor, launch));
        }
        Ok(removed)
    }

    /// The gateway's name for each actor that has one.
    #[must_use]
    pub fn names(&self) -> HashMap<String, String> {
        self.lock()
            .iter()
            .filter(|(_, entry)| !entry.name.is_empty())
            .map(|(actor, entry)| (actor.clone(), entry.name.clone()))
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A thread ends with the lock of the entries.
    #[cfg(test)]
    pub(crate) fn poison(&self) {
        std::thread::scope(|scope| {
            let ended = scope.spawn(|| {
                let _entries = self.entries.lock();
                panic!("a test ends a thread in the registry");
            });
            assert!(ended.join().is_err());
        });
    }
}

fn write_through(dir: &Path, actor: &str, entry: &Entry) -> std::io::Result<()> {
    let tmp = dir.join(format!("{actor}.json.tmp"));
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(entry)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, dir.join(format!("{actor}.json")))?;
    std::fs::File::open(dir)?.sync_all()
}

fn remove_through(dir: &Path, actor: &str) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(format!("{actor}.json"))) {
        Ok(()) => std::fs::File::open(dir)?.sync_all(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn names(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(actor, name)| ((*actor).to_string(), (*name).to_string()))
            .collect()
    }

    fn set(actors: &[&str]) -> HashSet<String> {
        actors.iter().map(|actor| (*actor).to_string()).collect()
    }

    /// The launch of a boot of the sandbox `id` with the route `route`.
    pub(crate) fn launched(id: &str, route: &str) -> Launched {
        Launched {
            sandbox_id: id.to_string(),
            actor_uid: "u1".to_string(),
            generation: "g1".to_string(),
            route: route.to_string(),
            leaf_sha256: "aa".to_string(),
            tls_spki: "3059".to_string(),
            workdir: "/app".to_string(),
            state: LaunchState::Launching,
            failure: None,
            activation_uid: None,
        }
    }

    #[test]
    fn names_stay_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Registry::open(dir.path().to_path_buf()).unwrap();

        let registry = open();
        registry.put("a1", "alice").unwrap();
        registry.put("a2", "bob").unwrap();
        // The gateway gave the sandbox no name: it shows under its id.
        registry.put("a3", "").unwrap();
        assert!(!registry.holds("a4"));

        let registry = open();
        assert_eq!(registry.names(), names(&[("a1", "alice"), ("a2", "bob")]));
        assert!(registry.holds("a3"));
        // A later start gives the name again, and a new one.
        registry.put("a1", "alice").unwrap();
        registry.put("a2", "carol").unwrap();
        registry.remove("a3").unwrap();
        registry.remove("a3").unwrap();

        let registry = open();
        assert_eq!(registry.names(), names(&[("a1", "alice"), ("a2", "carol")]));
        assert!(!registry.holds("a3"));
    }

    #[test]
    fn the_workspace_of_the_first_start_stays() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Registry::open(dir.path().to_path_buf()).unwrap();

        let registry = open();
        assert!(!registry.keep_workdir("a1", "/app").unwrap());
        registry.put("a1", "alice").unwrap();
        assert!(registry.keep_workdir("a1", "/app").unwrap());
        assert!(registry.keep_workdir("a1", "/app").unwrap());
        assert!(!registry.keep_workdir("a1", "/data").unwrap());
        // A later start gives a new name.
        registry.put("a1", "carol").unwrap();
        // A file of a driver that kept the name only.
        std::fs::write(dir.path().join("a2.json"), br#"{"name":"bob"}"#).unwrap();

        let registry = open();
        assert!(!registry.keep_workdir("a1", "/data").unwrap());
        assert!(registry.keep_workdir("a1", "/app").unwrap());
        assert!(registry.keep_workdir("a2", "/srv").unwrap());
        assert!(!registry.keep_workdir("a2", "/app").unwrap());
        assert_eq!(registry.names(), names(&[("a1", "carol"), ("a2", "bob")]));
    }

    #[test]
    fn sweep_removes_the_entries_of_missing_actors() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        for actor in ["kept", "gone"] {
            registry.put(actor, actor).unwrap();
        }
        let launch = launched("gone", "rt-0000000000000001");
        registry.put_launch("gone", launch.clone()).unwrap();
        assert_eq!(
            registry.sweep(&set(&["kept"])).unwrap(),
            [("gone".to_string(), Some(launch))]
        );

        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(registry.names(), names(&[("kept", "kept")]));
    }

    #[test]
    fn the_launch_of_a_boot_stays_across_reopen_and_the_next_one_takes_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Registry::open(dir.path().to_path_buf()).unwrap();
        let (first, second) = (
            launched("a1", "rt-0000000000000001"),
            launched("a1", "rt-0000000000000002"),
        );

        let registry = open();
        assert_eq!(
            registry.put_launch("a1", first.clone()).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        registry.put("a1", "alice").unwrap();
        assert!(registry.keep_workdir("a1", "/app").unwrap());
        assert_eq!(registry.launch("a1"), None);
        assert_eq!(registry.put_launch("a1", first.clone()).unwrap(), None);
        assert_eq!(registry.by_route(&first.route).unwrap().unwrap().1, first);

        // A state goes on for the route and from the states that the
        // caller names only.
        let stopping = [LaunchState::Launching, LaunchState::Launched];
        let moved = |registry: &Registry, route: &str, from: &[LaunchState], to| {
            let moved = registry.move_launch("a1", route, from, to).unwrap();
            moved.map(|launch| launch.state)
        };
        let to = LaunchState::Stopping;
        assert_eq!(moved(&registry, &second.route, &stopping, to), None);
        assert_eq!(moved(&registry, &first.route, &[to], to), None);
        assert_eq!(moved(&registry, &first.route, &stopping, to), Some(to));
        assert_eq!(moved(&registry, &first.route, &stopping, to), None);

        // The file has each field, and no key or certificate.
        let registry = open();
        let kept = Launched {
            state: LaunchState::Stopping,
            ..first.clone()
        };
        assert_eq!(registry.launch("a1"), Some(kept.clone()));
        assert_eq!(registry.launches(), [("a1".to_string(), kept.clone())]);
        let file = std::fs::read_to_string(dir.path().join("a1.json")).unwrap();
        assert_eq!(
            file,
            concat!(
                r#"{"name":"alice","workdir":"/app","launch":{"sandbox_id":"a1","actor_uid":"u1","#,
                r#""generation":"g1","route":"rt-0000000000000001","leaf_sha256":"aa","#,
                r#""tls_spki":"3059","workdir":"/app","state":"stopping"}}"#
            )
        );
        // The name and the workspace stay with a new name and a new launch.
        registry.put("a1", "carol").unwrap();
        assert_eq!(registry.launch("a1"), Some(kept.clone()));
        assert_eq!(
            registry.put_launch("a1", second.clone()).unwrap(),
            Some(kept)
        );
        assert!(registry.keep_workdir("a1", "/app").unwrap());

        // The route of the boot before is of no actor.
        let registry = open();
        assert_eq!(registry.by_route(&first.route), Ok(None));
        let found = registry.by_route(&second.route).unwrap().unwrap();
        assert_eq!(found, ("a1".to_string(), second.clone()));
        let failed = registry
            .change_launch("a1", |launch| {
                Some(Launched {
                    failure: Some("a fixed text".to_string()),
                    ..launch.clone()
                })
            })
            .unwrap()
            .unwrap();
        assert_eq!(open().launch("a1"), Some(failed));
        assert_eq!(registry.names(), names(&[("a1", "carol")]));

        registry.remove("a1").unwrap();
        assert_eq!(open().by_route(&second.route), Ok(None));
    }

    #[test]
    fn an_entry_writes_no_launch_before_a_boot_and_keeps_its_launch_with_a_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Registry::open(dir.path().to_path_buf()).unwrap();
        let registry = open();
        registry.put("a1", "alice").unwrap();
        let file = std::fs::read_to_string(dir.path().join("a1.json")).unwrap();
        assert_eq!(file, r#"{"name":"alice"}"#);

        let launch = launched("a1", "rt-0000000000000001");
        registry.put_launch("a1", launch.clone()).unwrap();
        assert!(registry.keep_workdir("a1", "/app").unwrap());
        assert_eq!(registry.launch("a1"), Some(launch.clone()));
        let registry = open();
        assert_eq!(registry.launch("a1"), Some(launch));
        assert!(!registry.keep_workdir("a1", "/data").unwrap());
    }

    #[test]
    fn a_launch_names_the_activation_of_its_boot_one_time() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Registry::open(dir.path().to_path_buf()).unwrap();
        let registry = open();
        let route = "rt-0000000000000001";
        let bind = |uid, route, generation, activation| {
            let bound = registry.bind_activation("a1", uid, route, generation, activation);
            bound.unwrap()
        };
        // No entry, and an entry with no launch.
        assert_eq!(bind("u1", route, "g1", "x1"), None);
        registry.put("a1", "alice").unwrap();
        assert_eq!(bind("u1", route, "g1", "x1"), None);

        let launch = Launched {
            state: LaunchState::Stopping,
            failure: Some("a fixed text".to_string()),
            ..launched("a1", route)
        };
        registry.put_launch("a1", launch.clone()).unwrap();
        // The record is of another actor, route or generation.
        for (uid, route, generation) in [
            ("u2", route, "g1"),
            ("u1", "rt-0000000000000002", "g1"),
            ("u1", route, "g"),
            ("u1", route, "g11"),
        ] {
            let bound = bind(uid, route, generation, "x1");
            assert_eq!(bound, None, "{uid} {route} {generation}");
        }
        assert_eq!(registry.launch("a1"), Some(launch.clone()));

        // The cause and the state stay.
        let bound = Launched {
            activation_uid: Some("x1".to_string()),
            ..launch
        };
        assert_eq!(bind("u1", route, "g1", "x1"), Some(bound.clone()));
        // The same activation again, and another one.
        assert_eq!(bind("u1", route, "g1", "x1"), None);
        assert_eq!(bind("u1", route, "g1", "x2"), None);
        assert_eq!(registry.launch("a1"), Some(bound.clone()));
        assert_eq!(open().launch("a1"), Some(bound));
        let file = std::fs::read_to_string(dir.path().join("a1.json")).unwrap();
        let end = r#""state":"stopping","failure":"a fixed text","activation_uid":"x1"}}"#;
        assert!(file.ends_with(end), "{file}");
    }

    #[test]
    fn a_launch_of_a_driver_that_named_no_activation_loads() {
        let dir = tempfile::tempdir().unwrap();
        let file = concat!(
            r#"{"name":"alice","workdir":"/app","launch":{"sandbox_id":"a1","actor_uid":"u1","#,
            r#""generation":"g1","route":"rt-0000000000000001","leaf_sha256":"aa","#,
            r#""tls_spki":"3059","workdir":"/app","state":"launching"}}"#
        );
        std::fs::write(dir.path().join("a1.json"), file).unwrap();
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        let launch = launched("a1", "rt-0000000000000001");
        assert_eq!(registry.launch("a1"), Some(launch));
    }

    #[test]
    fn a_registry_that_a_thread_left_in_a_write_does_not_say_what_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        registry.put("a1", "alice").unwrap();
        let launch = launched("a1", "rt-0000000000000001");
        registry.put_launch("a1", launch.clone()).unwrap();
        assert!(registry.by_route(&launch.route).unwrap().is_some());
        registry.poison();
        assert_eq!(registry.by_route(&launch.route), Err(Unreadable));
    }

    #[test]
    fn a_name_that_is_no_file_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::open(dir.path().join("sandboxes")).unwrap();
        for actor in ["../outside", "a/b", "..", ""] {
            assert_eq!(
                registry.put(actor, "name").unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput,
                "{actor:?}"
            );
        }
        assert!(!dir.path().join("outside.json").exists());
        assert!(registry.names().is_empty());
    }

    #[test]
    fn remove_takes_only_a_name_that_the_registry_holds() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.json");
        std::fs::write(&outside, b"{}").unwrap();
        let registry = Registry::open(dir.path().join("sandboxes")).unwrap();
        registry.remove("../outside").unwrap();
        assert!(outside.exists());
    }
}
