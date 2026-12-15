// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver keeps about each sandbox: the gateway's name for it, the
//! workspace of its first start, the launch of its current boot, why it
//! failed, and its explicit stop. One file for each actor, written through
//! to the disk before a call returns, so a driver restart and a host crash
//! keep them. No file holds a secret.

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
    /// None for a sandbox that did not fail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed: Option<Failed>,
    /// None for a sandbox that got no explicit stop since its last launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop: Option<ExplicitStop>,
    /// The uid of the actor of the sandbox, from the create that made the
    /// actor (`bind`) or from an explicit stop of an entry with no launch.
    /// A launch ends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    actor_uid: Option<String>,
}

impl Entry {
    fn view(&self) -> View {
        View {
            name: self.name.clone(),
            launch: self.launch.clone(),
            failed: self.failed.clone(),
            stop: self.stop.clone(),
            actor_uid: self.actor_uid.clone(),
        }
    }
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
    /// Substrate's name for the boot (`actor_activation_uid`), from the
    /// answer of the resume that made it. None in a record of an older
    /// driver, for a boot whose start got no such answer, and in a driver
    /// whose write of it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_uid: Option<String>,
    /// The driver found the launch `launching` when it started, and it
    /// goes on with the resume of that boot until a read shows the actor
    /// not RESUMING (`Launches::end_resume`). Only on a `retired` launch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_resume: bool,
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
    /// sandbox makes the launch `launched` again, after a read that shows
    /// the actor running with the activation of the launch. No list of the
    /// actors does, and nothing does at the start of the driver: a list from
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

/// Why the sandbox of an actor failed. The cause is of one boot, and it
/// stays in the file when the launch of a later boot takes the place of the
/// launch of that boot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Failed {
    /// The uid, the route and the generation of the launch of that boot.
    pub actor_uid: String,
    pub route: String,
    pub generation: String,
    /// The text that the sandbox shows, in words of the driver.
    pub text: String,
    pub source: Source,
    /// Substrate's name for that boot, when its launch names it.
    pub activation: Option<String>,
    /// The call that the driver owes for `activation`.
    pub owes: Option<Owed>,
    /// A later start put a launch in the place of the one of that boot.
    pub superseded: bool,
}

impl Failed {
    /// The cause `text` of the boot of `launch`, from the supervisor pool.
    /// The driver owes no call for it.
    pub(crate) fn of(launch: &Launched, text: String) -> Self {
        Self {
            actor_uid: launch.actor_uid.clone(),
            route: launch.route.clone(),
            generation: launch.generation.clone(),
            text,
            source: Source::Supervisor,
            activation: launch.activation_uid.clone(),
            owes: None,
            superseded: false,
        }
    }
}

/// Who said that the sandbox failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    /// The supervisor pool, about the instance of the boot.
    Supervisor,
    /// An agent of the actor.
    Agent,
}

/// The call of Substrate that the driver owes for the boot of a cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Owed {
    /// SuspendActor.
    Suspend,
    /// RevertActor.
    Revert,
}

/// An explicit stop of the sandbox that the driver accepted. A stop that
/// is not confirmed permits no call of the driver by itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExplicitStop {
    /// The actor that the stop is of.
    pub actor_uid: String,
    pub target: Target,
    /// The actor stopped, and the stop acknowledges the cause of the actor.
    pub confirmed: bool,
}

/// What an explicit stop ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Target {
    /// The boot that the first read of the stop names.
    Unpinned,
    /// The boot of this activation.
    Boot(String),
    /// The stop reverts the actor. The activation is the one that the stop
    /// had or saw first, when there was one. A target stays `Revert`.
    Revert(Option<String>),
}

impl Target {
    /// The activation that the target names.
    pub(crate) fn activation(&self) -> Option<&str> {
        match self {
            Self::Unpinned | Self::Revert(None) => None,
            Self::Boot(activation) | Self::Revert(Some(activation)) => Some(activation),
        }
    }
}

/// What the registry has of an actor at one moment: the gateway's name for
/// its sandbox, the launch of its current boot, why its sandbox failed, and
/// its explicit stop.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct View {
    pub name: String,
    pub launch: Option<Launched>,
    pub failed: Option<Failed>,
    pub stop: Option<ExplicitStop>,
    /// The uid of the actor, from the create that made it or from an
    /// explicit stop of an entry with no launch: the entry names it still
    /// when that stop is gone.
    pub actor_uid: Option<String>,
}

impl View {
    /// The uid of the actor that the entry is of: the one of the launch,
    /// else of the cause, else of the stop, else `actor_uid`.
    pub(crate) fn uid(&self) -> Option<&str> {
        let launch = self.launch.as_ref().map(|launch| &launch.actor_uid);
        let failed = self.failed.as_ref().map(|failed| &failed.actor_uid);
        let stop = self.stop.as_ref().map(|stop| &stop.actor_uid);
        let kept = self.actor_uid.as_ref();
        launch.or(failed).or(stop).or(kept).map(String::as_str)
    }

    /// The explicit stop of the actor `uid`.
    pub(crate) fn stop_of(&self, uid: &str) -> Option<&ExplicitStop> {
        self.stop.as_ref().filter(|stop| stop.actor_uid == uid)
    }

    /// Why the sandbox of the actor `uid` failed, with or with no stop that
    /// acknowledges it. Nothing for the cause of another actor of the
    /// name, and for one that a later start superseded.
    pub(crate) fn kept_cause(&self, uid: &str) -> Option<&Failed> {
        let failed = self.failed.as_ref();
        failed.filter(|failed| failed.actor_uid == uid && !failed.superseded)
    }

    /// `kept_cause` that no confirmed stop of the actor acknowledges.
    pub(crate) fn cause(&self, uid: &str) -> Option<&Failed> {
        let acknowledged = self.stop_of(uid).is_some_and(|stop| stop.confirmed);
        self.kept_cause(uid).filter(|_| !acknowledged)
    }
}

/// The part of a file that only a driver before this one wrote: the cause
/// was a text on the launch.
#[derive(Deserialize)]
struct Before {
    launch: Option<BeforeLaunch>,
}

#[derive(Deserialize)]
struct BeforeLaunch {
    failure: Option<String>,
}

/// How the text of a driver before this one begins for an instance that
/// ended with an exit code. `converted` keeps no cause for it.
const EXITED: &str = "the sandbox instance ended with exit code ";

/// `entry` of a driver before this one, whose launch had the cause `text`,
/// as this driver keeps it: the boot is over, and the cause is beside the
/// launch. An entry with a text of `EXITED` keeps its launch as it is, and
/// has no cause.
fn converted(entry: Entry, text: String) -> Entry {
    let Some(launch) = entry.launch.clone().filter(|_| !text.starts_with(EXITED)) else {
        return entry;
    };
    Entry {
        failed: Some(Failed::of(&launch, text)),
        launch: Some(Launched {
            state: LaunchState::Retired,
            ..launch
        }),
        ..entry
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
    /// The entries of the files of `dir`. The file of a driver that kept
    /// the cause on the launch gets the form of this driver here, one time
    /// (`converted`).
    pub fn open(dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let mut entries = HashMap::new();
        // Before the loop: it writes to `dir`.
        let files: Vec<_> = std::fs::read_dir(&dir)?.collect();
        for file in files {
            let path = file?.path();
            let Some(actor) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
            else {
                continue;
            };
            let invalid = |e: serde_json::Error| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}: {e}", path.display()),
                )
            };
            let bytes = std::fs::read(&path)?;
            let mut entry: Entry = serde_json::from_slice(&bytes).map_err(invalid)?;
            let before: Before = serde_json::from_slice(&bytes).map_err(invalid)?;
            if let Some(text) = before.launch.and_then(|launch| launch.failure) {
                entry = converted(entry, text);
                write_through(&dir, actor, &entry)?;
            }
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
            // No write for an entry of that name that names an actor. An
            // entry of no actor goes to the file again: the write of a uid
            // can fail after its rename, and the file then names an actor
            // that the map does not.
            Some(entry) if entry.name == name && entry.view().uid().is_some() => return Ok(()),
            Some(entry) => Entry {
                name: name.to_string(),
                ..entry.clone()
            },
            None => Entry {
                name: name.to_string(),
                workdir: None,
                launch: None,
                failed: None,
                stop: None,
                actor_uid: None,
            },
        };
        write_through(&self.dir, actor, &entry)?;
        entries.insert(actor.to_string(), entry);
        Ok(())
    }

    /// The sandbox of `actor` is of the actor `uid`, which a create of the
    /// sandbox made now. A create sends `CreateActor` only for an entry
    /// that names no actor, which has no launch, no cause and no stop.
    /// Nothing for an actor that runs no sandbox of this driver.
    pub fn bind(&self, actor: &str, uid: &str) -> std::io::Result<()> {
        self.rebind(actor, Some(uid))
    }

    /// The sandbox of `actor` is of no actor: a read showed that the one
    /// that the entry names is gone. Its launch, its cause and its stop
    /// go in the same write. The caller ends that launch first. Nothing
    /// for an entry of no actor.
    pub fn unbind(&self, actor: &str) -> std::io::Result<()> {
        self.rebind(actor, None)
    }

    /// The entry of `actor` names `uid` and has nothing of another actor.
    fn rebind(&self, actor: &str, uid: Option<&str>) -> std::io::Result<()> {
        let mut entries = self.lock();
        let other = entries.get(actor).filter(|entry| entry.view().uid() != uid);
        let Some(entry) = other else {
            return Ok(());
        };
        let entry = Entry {
            launch: None,
            failed: None,
            stop: None,
            actor_uid: uid.map(str::to_string),
            ..entry.clone()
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
    /// of the one before, which this returns. The same write supersedes the
    /// cause that the entry has, and what the driver owes for it, and ends
    /// the explicit stop of the entry and the uid that a stop gave it. An
    /// error for an actor that runs no sandbox of this driver.
    pub fn put_launch(&self, actor: &str, launch: Launched) -> std::io::Result<Option<Launched>> {
        let mut entries = self.lock();
        let Some(entry) = entries.get(actor) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("the driver has no sandbox for the actor {actor}"),
            ));
        };
        let before = entry.launch.clone();
        let failed = entry.failed.clone().map(|failed| Failed {
            owes: None,
            superseded: true,
            ..failed
        });
        let entry = Entry {
            launch: Some(launch),
            failed,
            stop: None,
            actor_uid: None,
            ..entry.clone()
        };
        write_through(&self.dir, actor, &entry)?;
        entries.insert(actor.to_string(), entry);
        Ok(before)
    }

    /// The name, the launch, the cause and the explicit stop of `actor`, as
    /// one value. Nothing for an actor that runs no sandbox of this driver.
    #[must_use]
    pub(crate) fn view(&self, actor: &str) -> Option<View> {
        self.lock().get(actor).map(Entry::view)
    }

    /// `view` of each actor, all at one moment.
    #[must_use]
    pub(crate) fn views(&self) -> HashMap<String, View> {
        let entries = self.lock();
        let views = entries.iter();
        views
            .map(|(actor, entry)| (actor.clone(), entry.view()))
            .collect()
    }

    /// Change the view of `actor` to what `change` makes of it, in one
    /// write. `change` returns nothing for an entry that stays as it is.
    /// The view after the change, and nothing when nothing changed.
    pub(crate) fn change(
        &self,
        actor: &str,
        change: impl FnOnce(&View) -> Option<View>,
    ) -> std::io::Result<Option<View>> {
        let mut entries = self.lock();
        let Some(entry) = entries.get(actor) else {
            return Ok(None);
        };
        let Some(changed) = change(&entry.view()) else {
            return Ok(None);
        };
        let entry = Entry {
            name: changed.name.clone(),
            launch: changed.launch.clone(),
            failed: changed.failed.clone(),
            stop: changed.stop.clone(),
            actor_uid: changed.actor_uid.clone(),
            ..entry.clone()
        };
        write_through(&self.dir, actor, &entry)?;
        entries.insert(actor.to_string(), entry);
        Ok(Some(changed))
    }

    /// Change the launch of `actor` to what `change` makes of it. `change`
    /// returns nothing for a launch that stays as it is. The launch after
    /// the change, and nothing when nothing changed.
    pub fn change_launch(
        &self,
        actor: &str,
        change: impl FnOnce(&Launched) -> Option<Launched>,
    ) -> std::io::Result<Option<Launched>> {
        let changed = self.change(actor, |view| {
            let launch = view.launch.as_ref().and_then(change)?;
            Some(View {
                launch: Some(launch),
                ..view.clone()
            })
        })?;
        Ok(changed.and_then(|view| view.launch))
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
    /// cause of that boot names it in the same write. The launch after
    /// that, and nothing for another launch and for one that names an
    /// activation.
    pub fn bind_activation(
        &self,
        actor: &str,
        uid: &str,
        route: &str,
        generation: &str,
        activation: &str,
    ) -> std::io::Result<Option<Launched>> {
        let bound = self.change(actor, |view| {
            let launch = view.launch.as_ref()?;
            let own =
                launch.actor_uid == uid && launch.route == route && launch.generation == generation;
            if !own || launch.activation_uid.is_some() {
                return None;
            }
            let activation = Some(activation.to_string());
            let failed = view.failed.clone().map(|failed| {
                let of_boot = failed.actor_uid == uid
                    && failed.route == route
                    && failed.generation == generation;
                Failed {
                    activation: if of_boot {
                        activation.clone()
                    } else {
                        failed.activation.clone()
                    },
                    ..failed
                }
            });
            Some(View {
                launch: Some(Launched {
                    activation_uid: activation,
                    ..launch.clone()
                }),
                failed,
                ..view.clone()
            })
        })?;
        Ok(bound.and_then(|view| view.launch))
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

    /// The launch of `actor` is `retired` in this process, with no write.
    /// For an entry whose actor is gone and whose file `remove` did not
    /// take away, and for a launch that `Launches::retire` ended: the
    /// entry and its uid stay, and no reader of the registry gets a boot
    /// that goes on. The file, when it is still there, says what it said.
    pub fn fence(&self, actor: &str) {
        let mut entries = self.lock();
        let entry = entries.get_mut(actor);
        if let Some(launch) = entry.and_then(|entry| entry.launch.as_mut()) {
            launch.state = LaunchState::Retired;
        }
    }

    /// Each actor with an entry that is not in `live`, with the launch
    /// that it has, in the order of the names. No entry changes: `remove`
    /// can take a file away and then fail, so the caller has the routes
    /// before the first removal.
    #[must_use]
    pub fn orphans(&self, live: &HashSet<String>) -> Vec<(String, Option<Launched>)> {
        let entries = self.lock();
        let gone = entries.iter().filter(|(actor, _)| !live.contains(*actor));
        let mut gone: Vec<_> = gone
            .map(|(actor, entry)| (actor.clone(), entry.launch.clone()))
            .collect();
        gone.sort_by(|(a, _), (b, _)| a.cmp(b));
        gone
    }

    /// The gateway's name for each actor that has one.
    #[cfg(test)]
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

    /// The view of an entry that has the name `name` only.
    fn only(name: &str) -> View {
        View {
            name: name.to_string(),
            ..View::default()
        }
    }

    fn set(actors: &[&str]) -> HashSet<String> {
        actors.iter().map(|actor| (*actor).to_string()).collect()
    }

    #[test]
    fn bind_names_the_actor_that_a_create_made_on_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        registry.put("alice", "sandbox-a").unwrap();
        registry.keep_workdir("alice", "/app").unwrap();
        registry.bind("alice", "u1").unwrap();
        assert_eq!(registry.view("alice").unwrap().uid(), Some("u1"));
        // The launch of the actor `u1`, and the same actor again.
        let launch = launched("alice", "rt-0000000000000001");
        registry.put_launch("alice", launch.clone()).unwrap();
        registry.bind("alice", "u1").unwrap();
        assert_eq!(registry.launch("alice"), Some(launch));
        // A create made the actor `u2`: what the entry has of `u1` goes.
        // `bob` has no entry.
        registry.bind("alice", "u2").unwrap();
        registry.bind("bob", "u3").unwrap();
        let of_u2 = View {
            name: "sandbox-a".to_string(),
            actor_uid: Some("u2".to_string()),
            ..View::default()
        };
        for registry in [registry, Registry::open(dir.path().to_path_buf()).unwrap()] {
            assert_eq!(registry.view("alice"), Some(of_u2.clone()));
            // The workspace of the sandbox stays.
            assert!(!registry.keep_workdir("alice", "/other").unwrap());
            assert!(!registry.holds("bob"));
        }
    }

    /// The file of the actor `a1` with the launch of `launched`, up to the
    /// state of the launch.
    const HEAD: &str = concat!(
        r#"{"name":"alice","workdir":"/app","launch":{"sandbox_id":"a1","actor_uid":"u1","#,
        r#""generation":"g1","route":"rt-0000000000000001","leaf_sha256":"aa","#,
        r#""tls_spki":"3059","workdir":"/app","state":"#
    );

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
            activation_uid: None,
            cut_resume: false,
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
    fn orphans_names_the_entries_of_missing_actors_and_removes_none() {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        for actor in ["kept", "gone", "away"] {
            registry.put(actor, actor).unwrap();
        }
        let launch = launched("gone", "rt-0000000000000001");
        registry.put_launch("gone", launch.clone()).unwrap();
        assert_eq!(
            registry.orphans(&set(&["kept"])),
            [
                ("away".to_string(), None),
                ("gone".to_string(), Some(launch))
            ]
        );

        let all = names(&[("kept", "kept"), ("gone", "gone"), ("away", "away")]);
        assert_eq!(registry.names(), all);
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(registry.names(), all);
    }

    #[test]
    fn a_file_that_is_no_entry_stops_the_load_and_each_file_stays() {
        // No JSON, and a launch with a state that this driver does not know.
        let unknown = format!("{HEAD}\"owed\"}}}}");
        for bad in ["{\"name\":", unknown.as_str()] {
            let dir = tempfile::tempdir().unwrap();
            let registry = Registry::open(dir.path().to_path_buf()).unwrap();
            registry.put("good", "sandbox-a").unwrap();
            drop(registry);
            let file = dir.path().join("bad.json");
            std::fs::write(&file, bad).unwrap();

            let err = Registry::open(dir.path().to_path_buf()).err().unwrap();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{bad}");
            assert!(err.to_string().contains("bad.json"), "{err}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), bad);
            assert!(dir.path().join("good.json").exists());
        }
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
        let retired = registry
            .change_launch("a1", |launch| {
                Some(Launched {
                    state: LaunchState::Retired,
                    ..launch.clone()
                })
            })
            .unwrap()
            .unwrap();
        assert_eq!(open().launch("a1"), Some(retired));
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
            ..launched("a1", route)
        };
        registry.put_launch("a1", launch.clone()).unwrap();
        // The boot failed before the answer of its resume came.
        let cause = Failed::of(&launch, "a fixed text".to_string());
        let fails = |view: &View| {
            Some(View {
                failed: Some(cause.clone()),
                ..view.clone()
            })
        };
        registry.change("a1", fails).unwrap().unwrap();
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
        assert_eq!(registry.view("a1").unwrap().failed, Some(cause.clone()));

        // The state stays, and the cause of the boot names the activation
        // too.
        let bound = Launched {
            activation_uid: Some("x1".to_string()),
            ..launch
        };
        assert_eq!(bind("u1", route, "g1", "x1"), Some(bound.clone()));
        // The same activation again, and another one.
        assert_eq!(bind("u1", route, "g1", "x1"), None);
        assert_eq!(bind("u1", route, "g1", "x2"), None);
        let view = Some(View {
            launch: Some(bound),
            failed: Some(Failed {
                activation: Some("x1".to_string()),
                ..cause.clone()
            }),
            ..only("alice")
        });
        assert_eq!(registry.view("a1"), view);
        assert_eq!(open().view("a1"), view);
        let file = std::fs::read_to_string(dir.path().join("a1.json")).unwrap();
        let end = concat!(
            r#""state":"stopping","activation_uid":"x1"},"failed":{"actor_uid":"u1","#,
            r#""route":"rt-0000000000000001","generation":"g1","text":"a fixed text","#,
            r#""source":"supervisor","activation":"x1","owes":null,"superseded":false}}"#
        );
        assert!(file.ends_with(end), "{file}");
    }

    #[test]
    fn the_launch_of_a_later_boot_supersedes_the_cause_of_the_boot_before() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Registry::open(dir.path().to_path_buf()).unwrap();
        let registry = open();
        registry.put("a1", "alice").unwrap();
        let first = Launched {
            state: LaunchState::Launched,
            activation_uid: Some("x1".to_string()),
            ..launched("a1", "rt-0000000000000001")
        };
        registry.put_launch("a1", first.clone()).unwrap();
        // The boot failed, and the driver owes a call for it.
        let cause = Failed {
            owes: Some(Owed::Suspend),
            ..Failed::of(&first, "a fixed text".to_string())
        };
        let fails = |view: &View| {
            Some(View {
                failed: Some(cause.clone()),
                ..view.clone()
            })
        };
        let failed = registry.change("a1", fails).unwrap().unwrap();
        assert_eq!(failed.launch, Some(first));
        assert_eq!(failed.cause("u1"), Some(&cause));
        assert_eq!(open().view("a1"), Some(failed.clone()));
        // A change that changes nothing, and one of an actor with no entry.
        assert_eq!(registry.change("a1", |_| None).unwrap(), None);
        assert_eq!(registry.change("a2", fails).unwrap(), None);
        assert_eq!(registry.view("a1"), Some(failed));
        // An actor with no entry has no view. One with a name only has one.
        assert_eq!(registry.view("a2"), None);
        registry.put("a3", "carol").unwrap();
        assert_eq!(registry.view("a3"), Some(only("carol")));
        let views = registry.views();
        assert_eq!(views.len(), 2);
        assert_eq!(views.get("a1"), registry.view("a1").as_ref());
        assert_eq!(views.get("a3"), Some(&only("carol")));

        // The next boot: the text stays in the file. The sandbox has no
        // cause, and the driver owes no call.
        let second = launched("a1", "rt-0000000000000002");
        registry.put_launch("a1", second.clone()).unwrap();
        let superseded = Failed {
            owes: None,
            superseded: true,
            ..cause.clone()
        };
        let view = registry.view("a1").unwrap();
        assert_eq!(view.failed, Some(superseded.clone()));
        assert_eq!(view.cause("u1"), None);
        // The activation of the next boot is not the one of that cause.
        let bound = Launched {
            activation_uid: Some("x2".to_string()),
            ..second
        };
        let named = registry.bind_activation("a1", "u1", &bound.route, "g1", "x2");
        assert_eq!(named.unwrap(), Some(bound.clone()));
        let view = Some(View {
            launch: Some(bound),
            failed: Some(superseded),
            ..only("alice")
        });
        assert_eq!(registry.view("a1"), view);
        assert_eq!(open().view("a1"), view);
    }

    #[test]
    fn an_explicit_stop_stays_across_reopen_until_the_next_launch() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Registry::open(dir.path().to_path_buf()).unwrap();
        let registry = open();
        registry.put("a1", "alice").unwrap();
        let file = || std::fs::read_to_string(dir.path().join("a1.json")).unwrap();
        let targets = [
            (Target::Unpinned, r#""unpinned""#),
            (Target::Boot("x1".to_string()), r#"{"boot":"x1"}"#),
            (Target::Revert(Some("x1".to_string())), r#"{"revert":"x1"}"#),
            (Target::Revert(None), r#"{"revert":null}"#),
        ];
        for (confirmed, (target, form)) in [false, true]
            .into_iter()
            .flat_map(|confirmed| targets.clone().map(|target| (confirmed, target)))
        {
            let stop = ExplicitStop {
                actor_uid: "u1".to_string(),
                target,
                confirmed,
            };
            let stops = |view: &View| {
                Some(View {
                    stop: Some(stop.clone()),
                    ..view.clone()
                })
            };
            registry.change("a1", stops).unwrap().unwrap();
            let view = View {
                stop: Some(stop.clone()),
                ..only("alice")
            };
            assert_eq!(registry.view("a1").as_ref(), Some(&view));
            assert_eq!(open().view("a1").as_ref(), Some(&view));
            let end =
                format!(r#""stop":{{"actor_uid":"u1","target":{form},"confirmed":{confirmed}}}}}"#);
            assert!(file().ends_with(&end), "{}", file());
            // The entry is of the actor of the stop.
            assert_eq!(view.uid(), Some("u1"));
        }

        // An entry with no launch keeps the uid of the actor when the stop
        // goes. A change writes each part of the view: the name too.
        let stop = registry.view("a1").unwrap().stop;
        let kept = View {
            actor_uid: Some("u1".to_string()),
            ..only("carol")
        };
        let keeps = |_: &View| Some(kept.clone());
        registry.change("a1", keeps).unwrap().unwrap();
        assert_eq!(open().view("a1").as_ref(), Some(&kept));
        assert!(file().ends_with(r#","actor_uid":"u1"}"#), "{}", file());
        assert_eq!(kept.uid(), Some("u1"));

        // The launch of the next boot ends the stop and that uid, in its
        // own write.
        let stopped = View { stop, ..kept };
        registry.change("a1", |_| Some(stopped)).unwrap().unwrap();
        let launch = launched("a1", "rt-0000000000000001");
        registry.put_launch("a1", launch.clone()).unwrap();
        let view = Some(View {
            launch: Some(launch),
            ..only("carol")
        });
        assert_eq!(registry.view("a1"), view);
        assert_eq!(open().view("a1"), view);
        assert!(file().ends_with(r#""state":"launching"}}"#), "{}", file());
    }

    #[test]
    fn a_file_of_a_driver_that_kept_the_cause_on_the_launch_gets_the_form_of_this_driver() {
        use crate::supervision::SUPERVISOR_FAILED;
        use crate::verdict::NOT_HOSTED;
        use LaunchState::{Launched as Live, Retired, Stopping};
        use openshell_core::driver_utils::WORKSPACE_VALIDATION_FAILED_MESSAGE;

        const EXIT_3: &str = "the sandbox instance ended with exit code 3";
        // The state and the cause of the launch of that driver, the
        // activation that it names, the state after the load, and whether
        // the sandbox has the cause.
        let rows = [
            (
                Live,
                WORKSPACE_VALIDATION_FAILED_MESSAGE,
                Some("x1"),
                Retired,
                true,
            ),
            (Stopping, SUPERVISOR_FAILED, None, Retired, true),
            (Retired, NOT_HOSTED, None, Retired, true),
            (Live, EXIT_3, Some("x1"), Live, false),
            (Stopping, EXIT_3, None, Stopping, false),
            (Retired, EXIT_3, None, Retired, false),
        ];
        for (state, text, activation, after, cause) in rows {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a1.json");
            let named = activation.map_or(String::new(), |a| format!(r#","activation_uid":"{a}""#));
            let before = format!(r#"{HEAD}"{}","failure":"{text}"{named}}}}}"#, state.name());
            std::fs::write(&path, before).unwrap();

            let launch = Launched {
                state: after,
                activation_uid: activation.map(str::to_string),
                ..launched("a1", "rt-0000000000000001")
            };
            let failed = cause.then(|| Failed {
                actor_uid: "u1".to_string(),
                route: "rt-0000000000000001".to_string(),
                generation: "g1".to_string(),
                text: text.to_string(),
                source: Source::Supervisor,
                activation: activation.map(str::to_string),
                owes: None,
                superseded: false,
            });
            let view = Some(View {
                name: "alice".to_string(),
                launch: Some(launch),
                failed,
                ..View::default()
            });
            let file = if cause {
                let activation = activation.map_or("null".to_string(), |a| format!(r#""{a}""#));
                format!(
                    concat!(
                        r#"{}"retired"{}}},"failed":{{"actor_uid":"u1","#,
                        r#""route":"rt-0000000000000001","generation":"g1","text":"{}","#,
                        r#""source":"supervisor","activation":{},"owes":null,"superseded":false}}}}"#
                    ),
                    HEAD, named, text, activation
                )
            } else {
                format!(r#"{HEAD}"{}"{named}}}}}"#, after.name())
            };
            // The load, and the load after it.
            for _ in 0..2 {
                let registry = Registry::open(dir.path().to_path_buf()).unwrap();
                assert_eq!(registry.view("a1"), view, "{state:?} {text}");
                let kept = std::fs::read_to_string(&path).unwrap();
                assert_eq!(kept, file, "{state:?} {text}");
                assert_eq!(registry.names(), names(&[("a1", "alice")]));
            }
        }
    }

    #[test]
    fn a_conversion_that_cannot_make_its_temporary_file_fails_the_load_and_leaves_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Registry::open(dir.path().to_path_buf());
        let path = dir.path().join("a1.json");
        let before = format!(r#"{HEAD}"launched","failure":"a fixed text"}}}}"#);
        std::fs::write(&path, &before).unwrap();
        // A directory has the name of the temporary file: the write fails
        // before the rename.
        let in_the_way = dir.path().join("a1.json.tmp");
        std::fs::create_dir(&in_the_way).unwrap();
        assert!(open().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        // With no directory there, the load converts the file.
        std::fs::remove_dir(&in_the_way).unwrap();
        let view = open().unwrap().view("a1").unwrap();
        let cause = view.cause("u1").map(|cause| cause.text.as_str());
        assert_eq!(cause, Some("a fixed text"));
        let after = std::fs::read_to_string(&path).unwrap();
        assert_ne!(after, before);

        // The load of the converted file writes nothing: it works with the
        // directory there again.
        std::fs::create_dir(&in_the_way).unwrap();
        assert_eq!(open().unwrap().view("a1"), Some(view));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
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
    fn a_retired_launch_of_a_driver_before_cut_resume_loads_and_keeps_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = concat!(
            r#"{"name":"alice","workdir":"/app","launch":{"sandbox_id":"a1","actor_uid":"u1","#,
            r#""generation":"g1","route":"rt-0000000000000001","leaf_sha256":"aa","#,
            r#""tls_spki":"3059","workdir":"/app","state":"retired","activation_uid":"x1"}}"#
        );
        let path = dir.path().join("a1.json");
        std::fs::write(&path, file).unwrap();
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        let retired = Launched {
            state: LaunchState::Retired,
            activation_uid: Some("x1".to_string()),
            ..launched("a1", "rt-0000000000000001")
        };
        assert_eq!(registry.launch("a1"), Some(retired.clone()));
        // A write of that launch names no `cut_resume`.
        let same = |launch: &Launched| Some(launch.clone());
        registry.change_launch("a1", same).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), file);

        // `cut_resume` stays across reopen.
        let cut = Launched {
            cut_resume: true,
            ..retired
        };
        let marked = |_: &Launched| Some(cut.clone());
        registry.change_launch("a1", marked).unwrap();
        let registry = Registry::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(registry.launch("a1"), Some(cut));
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
