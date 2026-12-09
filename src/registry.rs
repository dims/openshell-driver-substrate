// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver keeps about each sandbox: the gateway's name for it and
//! the workspace of its first start. One file for each actor, written
//! through to the disk before a call returns, so a driver restart and a
//! host crash keep them. No file holds a secret.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

/// The file of an actor.
#[derive(Serialize, Deserialize)]
struct Entry {
    name: String,
    /// None before the first start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workdir: Option<String>,
}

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
        let workdir = match entries.get(actor) {
            Some(entry) if entry.name == name => return Ok(()),
            Some(entry) => entry.workdir.clone(),
            None => None,
        };
        let entry = Entry {
            name: name.to_string(),
            workdir,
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
            name: entry.name.clone(),
            workdir: Some(workdir.to_string()),
        };
        write_through(&self.dir, actor, &entry)?;
        entries.insert(actor.to_string(), entry);
        Ok(true)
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

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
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
        assert_eq!(registry.sweep(&set(&["kept"])).unwrap(), ["gone"]);

        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(registry.names(), names(&[("kept", "kept")]));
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
