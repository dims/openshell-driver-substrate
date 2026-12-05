// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The life of the agent. At each wakeup it asks the driver until the
//! driver says that the container runs what the driver holds. Only then the
//! probe gets its 200. Between wakeups it collects ended processes, and it
//! reports a child that ended.

use std::convert::Infallible;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use wire::{Manifest, Reply, Request, SecretKey};

use crate::args::Args;
use crate::child::{self, Pid};
use crate::gate::Gate;
use crate::rootphase::Failure;
use crate::{dns, http, listen, probe};

/// Between two looks for an ended process, while no wakeup is under way.
const TICK: Duration = Duration::from_millis(200);
/// Before the next question, after the driver said `wait`.
const WAIT: Duration = Duration::from_millis(200);
/// Before the next question, after a question failed or a child ended.
const RETRY: Duration = Duration::from_secs(1);
/// Between two reports of the same failure.
const REPORT: Duration = Duration::from_secs(30);
const LISTEN_POLL: Duration = Duration::from_millis(50);
/// A request of the probe waits this long for the driver's answer. Substrate
/// gives a request 250 ms (`internal/wakeupprobe`).
const HOLD: Duration = Duration::from_millis(100);

/// What the container runs.
enum Child {
    Nothing,
    Running(Running),
    /// Nothing, and the driver hears why.
    Failed(Failed),
}

struct Running {
    generation: String,
    pid: Pid,
    files: Vec<String>,
    grace: Duration,
}

struct Failed {
    /// The generation that ended or did not start.
    generation: Option<String>,
    text: String,
    /// When the driver hears it next.
    report: Instant,
}

struct Agent {
    args: Args,
    /// The key of this container. Each request goes to the driver in a box
    /// from it.
    key: SecretKey,
    /// The uid of this actor. Each request names it, and the agent takes a
    /// reply for it only.
    actor: String,
    gate: Arc<Gate>,
    child: Child,
}

/// Run the agent. It returns only when it cannot start.
pub fn run(mut args: Args, key: SecretKey) -> io::Result<Infallible> {
    let actor = actor_uid(&args.actor_uid_file)?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, args.probe_port))?;
    // Before the first thread: the phase changes the identity of one thread.
    let not_root = match args.root.take().map(|phase| phase.run()) {
        None | Some(Ok(())) => None,
        Some(Err(failure @ Failure::NotRoot(_))) => Some(failure.to_string()),
        Some(Err(failure @ Failure::AsRoot(_))) => {
            return Err(io::Error::other(failure.to_string()));
        }
    };
    // The key of the container is in this process. Another process of the
    // user reads it from `/proc` while the process is dumpable, and a change
    // of the user sets that as the kernel's `fs.suid_dumpable` says.
    #[cfg(target_os = "linux")]
    // SAFETY: prctl with integer arguments only.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let gate = Arc::new(Gate::default());
    probe::serve(listener, {
        let gate = gate.clone();
        move |_path| (if gate.probe(HOLD) { 200 } else { 503 }, String::new())
    });
    let mut agent = Agent {
        args,
        key,
        actor,
        gate,
        child: Child::Nothing,
    };
    match not_root {
        None => loop {
            agent.step();
        },
        // The process was never root and can start no child. The gate stays
        // shut, and the driver gets the reason.
        Some(text) => {
            agent.fail(None, text);
            loop {
                agent.report();
                std::thread::sleep(TICK);
            }
        }
    }
}

impl Agent {
    fn log(&self, text: impl std::fmt::Display) {
        eprintln!("agent[{}] {text}", self.args.role.name());
    }

    fn running(&self) -> Option<&Running> {
        match &self.child {
            Child::Running(running) => Some(running),
            Child::Nothing | Child::Failed(_) => None,
        }
    }

    fn step(&mut self) {
        let pid = self.running().map(|running| running.pid);
        if let Some(status) = child::collect(pid) {
            let generation = self.running().map(|running| running.generation.clone());
            self.clean_up();
            self.fail(generation, format!("the child ended ({status})"));
            std::thread::sleep(RETRY);
        }
        // Before the next question: the driver hears first why the last
        // answer did not hold.
        self.report();
        if self.gate.checking() {
            match self.ask() {
                Ok(Reply::Keep(_)) => self.gate.open(),
                Ok(Reply::Wait) => {
                    self.stop();
                    std::thread::sleep(WAIT);
                }
                Ok(Reply::Run(manifest)) => {
                    self.stop();
                    let generation = manifest.generation.clone();
                    if let Err(e) = self.start(manifest) {
                        self.stop();
                        self.fail(Some(generation), e);
                        std::thread::sleep(RETRY);
                    }
                }
                Err(e) => {
                    self.log(e);
                    self.gate.give_up();
                    std::thread::sleep(RETRY);
                }
            }
        } else {
            self.gate.wait(TICK);
        }
    }

    fn post(&self, request: &Request) -> Result<http::Response, String> {
        let (endpoint, resolver) = (&self.args.endpoint, self.args.dns);
        let address = dns::lookup(resolver, &endpoint.host)
            .map_err(|e| format!("the lookup of {} at {resolver}: {e}", endpoint.host))?;
        let host = format!("{}:{}", endpoint.host, endpoint.port);
        let address = SocketAddrV4::new(address, endpoint.port);
        let sealed = request.seal(&self.actor, &self.args.driver_key, &self.key);
        let response = http::post(address, &host, wire::PATH, &sealed)
            .map_err(|e| format!("the request to {host}: {e}"))?;
        if response.status != 200 {
            return Err(format!(
                "{host} answered {}: {}",
                response.status,
                String::from_utf8_lossy(&response.body).trim()
            ));
        }
        Ok(response)
    }

    fn ask(&self) -> Result<Reply, String> {
        // A key for this question: the reply opens with it only.
        let question = SecretKey::generate();
        let have = self.running().map(|running| running.generation.clone());
        let request = Request::Ask {
            have: have.clone(),
            key: question.public(),
        };
        let response = self.post(&request)?;
        // The token of another actor can be on the question when it comes
        // to the driver.
        let reply = Reply::open(
            &response.body,
            &self.args.driver_key,
            &question,
            &self.actor,
            self.args.role,
        )?;
        // The question can change on its way to the driver.
        match reply {
            Reply::Keep(kept) if have.as_ref() != Some(&kept) => Err(format!(
                "the driver keeps generation {kept}, and this container runs {}",
                have.as_deref().unwrap_or("no child")
            )),
            reply => Ok(reply),
        }
    }

    /// Write the files and start the child. The container runs the
    /// generation when the address of the manifest listens.
    fn start(&mut self, manifest: Manifest) -> Result<(), String> {
        let files: Vec<String> = manifest.files.iter().map(|f| f.path.clone()).collect();
        let started = manifest
            .files
            .iter()
            .try_for_each(|file| write_file(file).map_err(|e| format!("{}: {e}", file.path)))
            .and_then(|()| {
                child::start(&manifest.argv, &manifest.env)
                    .map_err(|e| format!("the start of {:?}: {e}", manifest.argv))
            });
        let pid = match started {
            Ok(pid) => pid,
            Err(e) => {
                remove_files(&files);
                return Err(e);
            }
        };
        self.log(format_args!(
            "generation {}: process {pid}",
            manifest.generation
        ));
        self.child = Child::Running(Running {
            generation: manifest.generation,
            pid,
            files,
            grace: Duration::from_secs(manifest.stop_grace_secs),
        });
        let Some(address) = manifest.wait_listen else {
            return Ok(());
        };
        loop {
            let table =
                fs::read_to_string(listen::TABLE).map_err(|e| format!("{}: {e}", listen::TABLE))?;
            if listen::listens(&table, address) {
                return Ok(());
            }
            if let Some(status) = child::collect(Some(pid)) {
                self.clean_up();
                return Err(format!(
                    "the child ended ({status}) before {address} listened"
                ));
            }
            std::thread::sleep(LISTEN_POLL);
        }
    }

    /// End the child and what it leaves.
    fn stop(&mut self) {
        if let Some(running) = self.running() {
            self.log(format_args!("generation {} stops", running.generation));
            child::stop(running.pid, running.grace);
            self.clean_up();
        }
    }

    /// The child is gone: the processes that it left and its files go too.
    fn clean_up(&mut self) {
        if let Some(running) = self.running() {
            child::sweep();
            remove_files(&running.files);
            self.child = Child::Nothing;
        }
    }

    fn fail(&mut self, generation: Option<String>, text: String) {
        self.log(&text);
        self.child = Child::Failed(Failed {
            generation,
            text,
            report: Instant::now(),
        });
    }

    fn report(&mut self) {
        let Child::Failed(failed) = &self.child else {
            return;
        };
        if Instant::now() < failed.report {
            return;
        }
        let request = Request::Failed {
            generation: failed.generation.clone(),
            text: failed.text.clone(),
        };
        if let Err(e) = self.post(&request) {
            self.log(format_args!("the report: {e}"));
        }
        if let Child::Failed(failed) = &mut self.child {
            failed.report = Instant::now() + REPORT;
        }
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

/// A new file takes the place of the old one. A missing directory is made
/// for this user only.
fn write_file(file: &wire::File) -> io::Result<()> {
    let path = Path::new(&file.path);
    if let Some(parent) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let mut new = OsString::from(path);
    new.push(".new");
    match fs::remove_file(&new) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(file.mode)
        .open(&new)?
        .write_all(file.data.as_bytes())?;
    fs::rename(&new, path)
}

fn remove_files(files: &[String]) {
    for file in files {
        match fs::remove_file(file) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("agent: {file} stays: {e}"),
        }
    }
}
