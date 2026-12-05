// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver keeps about each sandbox: the gateway's name for it,
//! whether the gateway stopped it, and the generation that its agents said
//! they run.
//! One file for each actor, written through to the disk before a call
//! returns, so a driver restart and a host crash keep them. No file holds a
//! secret.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Entry {
    /// Empty for an actor the driver only saw a stop of.
    name: String,
    /// The gateway stopped the sandbox and did not start it since. Any other
    /// suspension is Substrate's own and is reported as a wait, so the
    /// gateway keeps the sandbox's credentials for the supervisor's return.
    stopped: bool,
    /// The launch of the last start that both agents said they run. Empty
    /// before the first one.
    generation: String,
}

pub struct Registry {
    dir: PathBuf,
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
            let entry = serde_json::from_slice(&std::fs::read(&path)?).map_err(|e| {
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

    /// The gateway's name for the sandbox that `actor` runs.
    pub fn put(&self, actor: &str, name: &str) -> std::io::Result<()> {
        self.update(actor, |entry| entry.name = name.to_string())
    }

    pub fn set_stopped(&self, actor: &str, stopped: bool) -> std::io::Result<()> {
        self.update(actor, |entry| entry.stopped = stopped)
    }

    pub fn set_generation(&self, actor: &str, generation: &str) -> std::io::Result<()> {
        self.update(actor, |entry| entry.generation = generation.to_string())
    }

    /// The generation that the agents of the actor said they run, for an
    /// actor that the registry holds.
    #[must_use]
    pub fn generation(&self, actor: &str) -> Option<String> {
        self.lock().get(actor).map(|entry| entry.generation.clone())
    }

    pub fn remove(&self, actor: &str) -> std::io::Result<()> {
        let mut entries = self.lock();
        if entries.contains_key(actor) {
            remove_through(&self.dir, actor)?;
            entries.remove(actor);
        }
        Ok(())
    }

    /// Remove every entry whose actor is not in `live`; the actors removed.
    pub fn sweep(&self, live: &HashSet<String>) -> std::io::Result<Vec<String>> {
        let mut entries = self.lock();
        let gone: Vec<String> = entries
            .keys()
            .filter(|actor| !live.contains(*actor))
            .cloned()
            .collect();
        for actor in &gone {
            remove_through(&self.dir, actor)?;
            entries.remove(actor);
        }
        Ok(gone)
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

    /// The actors the gateway stopped.
    #[must_use]
    pub fn stopped(&self) -> HashSet<String> {
        self.lock()
            .iter()
            .filter(|(_, entry)| entry.stopped)
            .map(|(actor, _)| actor.clone())
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The file first, then the map, both under the lock: the map never
    /// holds what the disk does not.
    fn update(&self, actor: &str, change: impl FnOnce(&mut Entry)) -> std::io::Result<()> {
        // A create writes here before Substrate checked the name.
        if Path::new(actor).file_name() != Some(OsStr::new(actor)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{actor:?} is not a file name"),
            ));
        }
        let mut entries = self.lock();
        let before = entries.get(actor).cloned().unwrap_or_default();
        let mut entry = before.clone();
        change(&mut entry);
        if entry != before {
            write_through(&self.dir, actor, &entry)?;
            entries.insert(actor.to_string(), entry);
        }
        Ok(())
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
mod tests {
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

    #[test]
    fn names_and_stop_marks_stay_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Registry::open(dir.path().to_path_buf()).unwrap();

        let registry = open();
        registry.put("a1", "alice").unwrap();
        assert_eq!(registry.generation("a1").unwrap(), "");
        registry.set_generation("a1", "g7").unwrap();
        registry.set_stopped("a1", true).unwrap();
        // A stop of an actor that the registry does not know.
        registry.set_stopped("a2", true).unwrap();
        // No mark to clear: no entry and no file.
        registry.set_stopped("a3", false).unwrap();
        assert!(!dir.path().join("a3.json").exists());

        let registry = open();
        assert_eq!(registry.names(), names(&[("a1", "alice")]));
        assert_eq!(registry.stopped(), set(&["a1", "a2"]));
        assert_eq!(registry.generation("a1").unwrap(), "g7");
        assert_eq!(registry.generation("a3"), None);
        registry.set_stopped("a1", false).unwrap();
        registry.set_stopped("a1", false).unwrap();
        registry.remove("a2").unwrap();
        registry.remove("a2").unwrap();

        let registry = open();
        assert_eq!(registry.names(), names(&[("a1", "alice")]));
        assert!(registry.stopped().is_empty());
    }

    #[test]
    fn sweep_removes_the_entries_of_missing_actors() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        for actor in ["kept", "gone"] {
            registry.put(actor, actor).unwrap();
            registry.set_stopped(actor, true).unwrap();
        }
        assert_eq!(registry.sweep(&set(&["kept"])).unwrap(), ["gone"]);

        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(registry.names(), names(&[("kept", "kept")]));
        assert_eq!(registry.stopped(), set(&["kept"]));
    }

    #[test]
    fn a_name_that_is_no_file_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::open(dir.path().join("sandboxes")).unwrap();
        for actor in ["../outside", "a/b", "..", ""] {
            for result in [
                registry.put(actor, "name"),
                registry.set_stopped(actor, true),
            ] {
                assert_eq!(
                    result.unwrap_err().kind(),
                    std::io::ErrorKind::InvalidInput,
                    "{actor:?}"
                );
            }
        }
        assert!(!dir.path().join("outside.json").exists());
        assert!(registry.names().is_empty() && registry.stopped().is_empty());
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
