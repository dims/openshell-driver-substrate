// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The life of the agent: one boot of its container. It asks the driver for
//! the part of its container in the launch of the start that woke the actor,
//! and it starts that part. The wakeup probe gets 200 while the child of the
//! part runs. An agent starts one part in its life: the next start of the
//! sandbox is a boot, with a new agent. When the child ends, the agent says
//! so to the driver until the actor stops. The probe gets 200 again when
//! the driver knows that the start has no child in a container: the wakeup
//! ends then, and the driver fails the start with the report.

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::ffi::CString;
use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use wire::{Manifest, Request, SecretKey};

use crate::args::Args;
use crate::child::{self, Pid};
use crate::rootphase::{Failure, Prepared};
use crate::{dns, http, probe, relay};

/// Before the next question, after a question failed.
const RETRY: Duration = Duration::from_secs(1);
/// Between two reports of the same failure.
const REPORT: Duration = Duration::from_secs(30);
/// A probe request waits this long for the child. Substrate asks again 1 ms
/// after an answer, so a 503 at once is 1000 requests a second.
const HOLD: Duration = Duration::from_millis(100);

/// The wakeup probe gets 200 while it is true: while the child of the part
/// runs, and when the driver knows that the start has no child in a
/// container.
#[derive(Default)]
struct Passes {
    passes: Mutex<bool>,
    changed: Condvar,
}

impl Passes {
    fn set(&self, passes: bool) {
        *self.passes.lock().unwrap_or_else(PoisonError::into_inner) = passes;
        self.changed.notify_all();
    }

    /// True when the probe passes now or within `HOLD`.
    fn wait(&self) -> bool {
        let passes = self.passes.lock().unwrap_or_else(PoisonError::into_inner);
        let (passes, _) = self
            .changed
            .wait_timeout_while(passes, HOLD, |passes| !*passes)
            .unwrap_or_else(PoisonError::into_inner);
        *passes
    }
}

/// A request that got no 200.
struct NotTaken {
    text: String,
    /// A 4xx: the driver or the egress refused the request.
    refused: bool,
    /// A 409: the driver has the report of a container of this start, and
    /// gives out no part of it.
    over: bool,
}

struct Agent {
    args: Args,
    /// The key of this container. Each request goes to the driver in a box
    /// from it.
    key: SecretKey,
    /// The uid of this actor. Each request names it, and the agent takes a
    /// reply for it only.
    actor: String,
    /// The key of the TLS client of the relay. The agent makes it one time
    /// in its boot, and each question names its public key.
    tls: relay::Key,
    passes: Arc<Passes>,
}

/// Run the agent. It returns only when it cannot start.
pub fn run(args: Args, key: SecretKey) -> io::Result<Infallible> {
    let actor = actor_uid(&args.actor_uid_file)?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, args.probe_port))?;
    // Before the first thread: the phase changes the identity of one thread.
    let phase = match args.root.run() {
        Ok(prepared) => Ok(prepared),
        Err(failure @ (Failure::NotRoot(_) | Failure::Dropped(_))) => Err(failure.to_string()),
        Err(failure @ Failure::AsRoot(_)) => {
            return Err(io::Error::other(failure.to_string()));
        }
    };
    boot(args, key, actor, listener, phase)
}

/// The boot after the root phase. `phase` is what the phase left, or why
/// the container is not as the phase makes it.
fn boot(
    args: Args,
    key: SecretKey,
    actor: String,
    listener: TcpListener,
    phase: Result<Prepared, String>,
) -> io::Result<Infallible> {
    // The kernel collects the children of a process that ignores this
    // signal, and gives no status. The setting comes with the exec.
    // SAFETY: the default action, and no handler.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    // The key of the container is in this process. Another process of the
    // user reads it from `/proc` while the process is dumpable, and a change
    // of the user sets that as the kernel's `fs.suid_dumpable` says.
    #[cfg(target_os = "linux")]
    // SAFETY: prctl with integer arguments only.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // After the drop and with no dump: the key is in the memory of this
    // process only.
    let tls = relay::Key::generate().map_err(io::Error::other)?;
    let passes = Arc::new(Passes::default());
    probe::serve(listener, {
        let passes = passes.clone();
        move |_path| (if passes.wait() { 200 } else { 503 }, String::new())
    });
    let agent = Agent {
        args,
        key,
        actor,
        tls,
        passes,
    };
    let report = match phase {
        Ok(prepared) => agent.part(&prepared),
        // The container is not as the phase makes it: no child.
        Err(text) => Some((None, text, None)),
    };
    let report = report.map(|(generation, text, code)| {
        log(&text);
        Request::Failed {
            generation,
            text,
            code,
        }
    });
    let mut last = String::new();
    loop {
        // The driver holds a report in memory, so it goes again. One that
        // got no answer or a 5xx goes again soon.
        let pause = match report.as_ref().map(|report| agent.post(report)) {
            // The driver knows that the start has no child in a container.
            None | Some(Ok(_)) => {
                agent.passes.set(true);
                last.clear();
                REPORT
            }
            Some(Err(not_taken)) => {
                log_change(&mut last, format!("the report: {}", not_taken.text));
                if not_taken.refused { REPORT } else { RETRY }
            }
        };
        std::thread::sleep(pause);
        // Process 1 collects what ended in the meantime.
        child::collect();
    }
}

fn log(text: impl std::fmt::Display) {
    eprintln!("agent: {text}");
}

/// One line for a text while it repeats.
fn log_change(last: &mut String, text: String) {
    if *last != text {
        log(&text);
        *last = text;
    }
}

impl Agent {
    /// The one part of this boot, from the question to the end of its
    /// child. The result is what the driver hears then: the generation of
    /// the part, why the container has no child, and the exit code of a
    /// child that ended with one. None when the driver has a report of the
    /// start before the container has a part.
    fn part(&self, prepared: &Prepared) -> Option<(Option<String>, String, Option<i32>)> {
        // A question fails while no start of the actor is under way.
        let mut last = String::new();
        let manifest = loop {
            match self.ask(&prepared.workdir) {
                Ok(manifest) => break manifest,
                Err(e) => {
                    log_change(&mut last, e.text);
                    if e.over {
                        return None;
                    }
                    std::thread::sleep(RETRY);
                }
            }
        };
        let mut files = Files {
            dir: prepared.private.as_fd(),
            staged: Vec::new(),
        };
        let (text, code) = match self.start(&manifest, &mut files) {
            Ok((child, relay)) => {
                self.passes.set(true);
                let end = child::wait(child);
                self.passes.set(false);
                // The processes that the child left go too.
                child::sweep();
                // The relay is for the child: nothing accepts after it.
                drop(relay);
                match end {
                    Ok(status) => (format!("the child ended ({status})"), status.code()),
                    Err(e) => (format!("the wait for the child: {e}"), None),
                }
            }
            Err(e) => (e, None),
        };
        files.remove();
        Some((Some(manifest.generation), text, code))
    }

    fn post(&self, request: &Request) -> Result<http::Response, NotTaken> {
        let no_answer = |text| NotTaken {
            text,
            refused: false,
            over: false,
        };
        let (endpoint, resolver) = (&self.args.endpoint, self.args.dns);
        let address = dns::lookup(resolver, &endpoint.host).map_err(|e| {
            no_answer(format!(
                "the lookup of {} at {resolver}: {e}",
                endpoint.host
            ))
        })?;
        let host = format!("{}:{}", endpoint.host, endpoint.port);
        let address = SocketAddrV4::new(address, endpoint.port);
        let sealed = request.seal(&self.actor, &self.args.driver_key, &self.key);
        // At each request: Substrate can write a new CA.
        let ca = &self.args.egress_ca_file;
        let roots = fs::read(ca).map_err(|e| no_answer(format!("{}: {e}", ca.display())))?;
        let response = http::post(address, &endpoint.host, &roots, wire::PATH, &sealed)
            .map_err(|e| no_answer(format!("the request to {host}: {e}")))?;
        if response.status != 200 {
            return Err(NotTaken {
                text: format!("{host} answered {}: {}", response.status, response.text()),
                refused: (400..500).contains(&response.status),
                over: response.status == 409,
            });
        }
        Ok(response)
    }

    fn ask(&self, workdir: &str) -> Result<Manifest, NotTaken> {
        // A key for this question: the reply opens with it only.
        let question = SecretKey::generate();
        let request = Request::Ask {
            key: question.public(),
            workdir: Some(workdir.to_string()),
            tls_spki: Some(self.tls.spki().to_string()),
        };
        let response = self.post(&request)?;
        // The token of another actor can be on the question when it comes
        // to the driver.
        Manifest::open(
            &response.body,
            &self.args.driver_key,
            &question,
            &self.actor,
        )
        .map_err(|text| NotTaken {
            text,
            refused: false,
            over: false,
        })
    }

    /// The relay of a manifest, which accepts. The certificate of the
    /// manifest must be for the key of this boot.
    fn relay(&self, relay: &wire::Relay) -> Result<relay::Listening, String> {
        let upstream = relay::Upstream::new(relay, &self.tls, self.args.dns)
            .map_err(|e| format!("the relay: {e}"))?;
        relay::listen(relay.listen, upstream, log)
            .map_err(|e| format!("the relay: the listener on {}: {e}", relay.listen))
    }

    /// Write the files and start the child, behind the relay of the
    /// manifest. `files` has each name that the agent reserved then.
    fn start(
        &self,
        manifest: &Manifest,
        files: &mut Files,
    ) -> Result<(Pid, Option<relay::Listening>), String> {
        // Before the first file: a manifest with a wrong one writes nothing.
        let names = names(&self.args.root.private, &manifest.files)?;
        // The listener is there before the child.
        let relay = match &manifest.relay {
            Some(relay) => Some(self.relay(relay)?),
            None => None,
        };
        for (file, name) in manifest.files.iter().zip(names) {
            files
                .write(name, file)
                .map_err(|e| format!("{}: {e}", file.path))?;
        }
        let child = child::start(&manifest.argv, &manifest.env)
            .map_err(|e| format!("the start of {:?}: {e}", manifest.argv))?;
        log(format_args!(
            "generation {}: process {child}",
            manifest.generation
        ));
        Ok((child, relay))
    }
}

/// The uid of this actor, as Substrate writes it into `file`.
fn actor_uid(file: &Path) -> io::Result<String> {
    let uid = fs::read_to_string(file)
        .map_err(|e| io::Error::other(format!("{}: {e}", file.display())))?;
    match uid.trim() {
        "" => Err(io::Error::other(format!(
            "{} has no uid of an actor",
            file.display()
        ))),
        uid => Ok(uid.to_string()),
    }
}

/// The name of a file while the agent writes it.
fn new(name: &str) -> String {
    format!("{name}.new")
}

/// The name of each file of a manifest in `dir`, the directory of the
/// agent's files. Each file is directly in `dir`, and no file takes the
/// name of another one, or the name that another one has while the agent
/// writes it.
fn names<'a>(dir: &Path, files: &'a [wire::File]) -> Result<Vec<&'a str>, String> {
    let dir = dir.to_string_lossy();
    let mut taken = BTreeSet::new();
    let mut names = Vec::new();
    for file in files {
        let name = file
            .path
            .strip_prefix(&*dir)
            .and_then(|name| name.strip_prefix('/'))
            .filter(|name| !["", ".", ".."].contains(name) && !name.contains(['/', '\0']))
            .ok_or_else(|| format!("{}: the file is not directly in {dir}", file.path))?;
        if !taken.insert(name.to_string()) || !taken.insert(new(name)) {
            return Err(format!(
                "{}: another file of the manifest takes the name {name} or {}",
                file.path,
                new(name)
            ));
        }
        names.push(name);
    }
    Ok(names)
}

/// The files of a part in the directory of the agent's files. The agent
/// names each one by the open directory and a name in it. A path is no
/// name of it: the child can give the path of the directory to another
/// one.
struct Files<'a> {
    dir: BorrowedFd<'a>,
    /// The names that the agent reserved, two for each file, before it
    /// opened the file. A file that the agent did not write can have one.
    staged: Vec<CString>,
}

impl Files<'_> {
    /// A new file with the name `name`. It has that name when it is whole.
    fn write(&mut self, name: &str, file: &wire::File) -> io::Result<()> {
        let (whole, begun) = (CString::new(name)?, CString::new(new(name))?);
        self.staged.extend([whole.clone(), begun.clone()]);
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: openat reads a C string, and the directory is open.
        let begun_file =
            unsafe { libc::openat(self.dir.as_raw_fd(), begun.as_ptr(), flags, file.mode) };
        if begun_file < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor, which nothing else has.
        let mut begun_file = fs::File::from(unsafe { OwnedFd::from_raw_fd(begun_file) });
        begun_file.write_all(file.data.as_bytes())?;
        let dir = self.dir.as_raw_fd();
        // SAFETY: renameat reads two C strings, and the directory is open.
        if unsafe { libc::renameat(dir, begun.as_ptr(), dir, whole.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Each name that the agent reserved goes, also with a file that the
    /// agent did not write.
    fn remove(&self) {
        for name in &self.staged {
            // SAFETY: unlinkat reads a C string, and the directory is open.
            if unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) } == 0 {
                continue;
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::NotFound {
                let name = name.to_string_lossy();
                log(format_args!("the file {name} of the agent stays: {e}"));
            }
        }
    }
}

#[cfg(test)]
mod tests;
