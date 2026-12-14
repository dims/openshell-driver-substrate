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

use std::convert::Infallible;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use wire::{Listen, Manifest, Request, Role, SecretKey};

use crate::args::Args;
use crate::child::{self, Pid};
use crate::rootphase::Failure;
use crate::{dns, http, listen, probe, relay};

/// Before the next question, after a question failed.
const RETRY: Duration = Duration::from_secs(1);
/// Between two reports of the same failure.
const REPORT: Duration = Duration::from_secs(30);
const LISTEN_POLL: Duration = Duration::from_millis(50);
/// Between two questions of an agent that waits with its part.
const CHECK: Duration = Duration::from_secs(5);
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
    /// The directory that the workload starts in. The agent of the sandbox
    /// container names it in each question.
    workdir: Option<String>,
    /// The key of the TLS client of the relay. The agent of the sandbox
    /// container makes it one time in its boot, and each question names its
    /// public key.
    tls: Option<relay::Key>,
    passes: Arc<Passes>,
}

/// Run the agent. It returns only when it cannot start.
pub fn run(mut args: Args, key: SecretKey) -> io::Result<Infallible> {
    let actor = actor_uid(&args.actor_uid_file)?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, args.probe_port))?;
    // The kernel collects the children of a process that ignores this
    // signal, and gives no status. The setting comes with the exec.
    // SAFETY: the default action, and no handler.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    // Before the first thread: the phase changes the identity of one thread.
    let (workdir, no_phase) = match args.root.take().map(|phase| phase.run()) {
        None => (None, None),
        Some(Ok(workdir)) => (Some(workdir), None),
        Some(Err(failure @ (Failure::NotRoot(_) | Failure::Dropped(_)))) => {
            (None, Some(failure.to_string()))
        }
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
    // After the drop and with no dump: the key is in the memory of this
    // process only.
    let tls = match args.role {
        Role::Sandbox => Some(relay::Key::generate().map_err(io::Error::other)?),
        Role::Supervisor => None,
    };
    let passes = Arc::new(Passes::default());
    probe::serve(listener, {
        let passes = passes.clone();
        move |_path| (if passes.wait() { 200 } else { 503 }, String::new())
    });
    let agent = Agent {
        args,
        key,
        actor,
        workdir,
        tls,
        passes,
    };
    let report = match no_phase {
        None => agent.part(),
        // The container is not as the phase makes it: no child.
        Some(text) => Some((None, text, None)),
    };
    let report = report.map(|(generation, text, code)| {
        agent.log(&text);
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
                agent.log_change(&mut last, format!("the report: {}", not_taken.text));
                if not_taken.refused { REPORT } else { RETRY }
            }
        };
        std::thread::sleep(pause);
        // Process 1 collects what ended in the meantime.
        child::collect();
    }
}

fn log(role: Role, text: impl std::fmt::Display) {
    eprintln!("agent[{}] {text}", role.name());
}

impl Agent {
    fn log(&self, text: impl std::fmt::Display) {
        log(self.args.role, text);
    }

    /// One line for a text while it repeats.
    fn log_change(&self, last: &mut String, text: String) {
        if *last != text {
            self.log(&text);
            *last = text;
        }
    }

    /// The one part of this boot, from the question to the end of its
    /// child. The result is what the driver hears then: the generation of
    /// the part, why the container has no child, and the exit code of a
    /// child that ended with one. None when the driver has the report of the
    /// other container before this one has a part.
    fn part(&self) -> Option<(Option<String>, String, Option<i32>)> {
        // A question fails while no start of the actor is under way.
        let mut last = String::new();
        let mut manifest = loop {
            match self.ask() {
                Ok(manifest) => break manifest,
                Err(e) => {
                    self.log_change(&mut last, e.text);
                    if e.over {
                        return None;
                    }
                    std::thread::sleep(RETRY);
                }
            }
        };
        let (text, code) = match self.start(&mut manifest) {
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
        for file in &manifest.files {
            match fs::remove_file(&file.path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => self.log(format_args!("{} stays: {e}", file.path)),
            }
        }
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

    fn ask(&self) -> Result<Manifest, NotTaken> {
        // A key for this question: the reply opens with it only.
        let question = SecretKey::generate();
        let request = Request::Ask {
            key: question.public(),
            workdir: self.workdir.clone(),
            tls_spki: self.tls.as_ref().map(|tls| tls.spki().to_string()),
        };
        let response = self.post(&request)?;
        // The token of another actor can be on the question when it comes
        // to the driver.
        Manifest::open(
            &response.body,
            &self.args.driver_key,
            &question,
            &self.actor,
            self.args.role,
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
        let key = self
            .tls
            .as_ref()
            .ok_or("the relay: this container has no TLS key")?;
        let upstream = relay::Upstream::new(relay, key, self.args.dns)
            .map_err(|e| format!("the relay: {e}"))?;
        let role = self.args.role;
        relay::listen(relay.listen, upstream, move |line| log(role, line))
            .map_err(|e| format!("the relay: the listener on {}: {e}", relay.listen))
    }

    /// Write the files and start the child: behind the relay of the
    /// manifest, or when the address of the manifest listens. The part of a
    /// later start of this boot takes the place of `manifest` while the
    /// agent waits, and its wait begins then.
    fn start(&self, manifest: &mut Manifest) -> Result<(Pid, Option<relay::Listening>), String> {
        // The agent has the listener of a relay itself: it waits for none.
        let relay = match &manifest.relay {
            Some(relay) => Some(self.relay(relay)?),
            None => None,
        };
        let mut asked = Instant::now();
        let mut began = asked;
        let mut waits = None;
        while let Some(Listen { address, seconds }) =
            manifest.wait_listen.filter(|_| relay.is_none())
        {
            if waits.as_ref() != Some(&manifest.generation) {
                self.log(format_args!(
                    "generation {}: the wait for {address}",
                    manifest.generation
                ));
                waits = Some(manifest.generation.clone());
                began = Instant::now();
            }
            let table =
                fs::read_to_string(listen::TABLE).map_err(|e| format!("{}: {e}", listen::TABLE))?;
            if listen::listens(&table, address) {
                break;
            }
            if began.elapsed() >= Duration::from_secs(seconds.into()) {
                return Err(format!(
                    "the wait for {address} ended: nothing listens there after {seconds} s"
                ));
            }
            if asked.elapsed() >= CHECK {
                match self.ask() {
                    // The driver marks the part of that start as taken.
                    Ok(later) => *manifest = later,
                    // Nothing listens there when the other container has
                    // no child.
                    Err(e) if e.over => {
                        return Err(format!("the wait for {address} ended: {}", e.text));
                    }
                    Err(_) => {}
                }
                asked = Instant::now();
            }
            std::thread::sleep(LISTEN_POLL);
        }
        for file in &manifest.files {
            write_file(file).map_err(|e| format!("{}: {e}", file.path))?;
        }
        let child = child::start(&manifest.argv, &manifest.env)
            .map_err(|e| format!("the start of {:?}: {e}", manifest.argv))?;
        self.log(format_args!(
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::net::TcpStream;
    use std::sync::mpsc::{Receiver, channel};

    use rustls::pki_types::PrivateKeyDer;
    use rustls::{ServerConfig, ServerConnection, StreamOwned};

    use super::*;
    use crate::args::Endpoint;
    use crate::relay::testing::{ca, leaf};

    const ACTOR: &str = "actor-1";
    const LIMIT: Duration = Duration::from_secs(30);

    /// A driver that the test plays. No start is under way: it answers 404
    /// and gives each request of the agent.
    struct Driver {
        port: u16,
        key: SecretKey,
        /// The key of the agent's container.
        container: SecretKey,
        /// The certificate of the driver, which signs itself.
        ca: tempfile::NamedTempFile,
        requests: Receiver<Request>,
    }

    impl Driver {
        fn start() -> Self {
            let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_string()]).unwrap();
            let ca = tempfile::NamedTempFile::new().unwrap();
            fs::write(ca.path(), made.cert.pem()).unwrap();
            let tls = ServerConfig::builder_with_provider(http::provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![made.cert.der().clone()],
                    PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap(),
                )
                .unwrap();
            let tls = Arc::new(tls);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let (key, container) = (SecretKey::generate(), SecretKey::generate());
            let (seen, requests) = channel();
            let (own, of) = (key.clone(), container.public());
            std::thread::spawn(move || {
                for socket in listener.incoming() {
                    let connection = ServerConnection::new(tls.clone()).unwrap();
                    let mut stream = StreamOwned::new(connection, socket.unwrap());
                    let (actor, request) = Request::open(&body(&mut stream), &of, &own).unwrap();
                    assert_eq!(actor, ACTOR);
                    stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                        .unwrap();
                    stream.flush().unwrap();
                    seen.send(request.unwrap()).unwrap();
                }
            });
            Self {
                port,
                key,
                container,
                ca,
                requests,
            }
        }

        /// The agent of a container of `role`, after its start.
        fn agent(&self, role: Role) -> Agent {
            Agent {
                args: Args {
                    role,
                    endpoint: Endpoint {
                        host: "127.0.0.1".to_string(),
                        port: self.port,
                    },
                    driver_key: self.key.public(),
                    actor_uid_file: "/run/ate/actor-uid".into(),
                    egress_ca_file: self.ca.path().into(),
                    dns: "127.0.0.1:53".parse().unwrap(),
                    probe_port: 0,
                    root: None,
                },
                key: self.container.clone(),
                actor: ACTOR.to_string(),
                workdir: Some("/sandbox".to_string()),
                tls: (role == Role::Sandbox).then(|| relay::Key::generate().unwrap()),
                passes: Arc::default(),
            }
        }

        /// The key and the TLS key of the next question.
        fn question(&self) -> (wire::PublicKey, Option<String>) {
            match self.requests.recv_timeout(LIMIT).unwrap() {
                Request::Ask { key, tls_spki, .. } => (key, tls_spki),
                failed @ Request::Failed { .. } => panic!("{failed:?}"),
            }
        }
    }

    /// The body of one request.
    fn body(stream: &mut impl Read) -> Vec<u8> {
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            if let Some(head) = request.windows(4).position(|end| end == b"\r\n\r\n") {
                let length: usize = String::from_utf8_lossy(&request[..head])
                    .lines()
                    .find_map(|line| line.strip_prefix("Content-Length: "))
                    .expect("a request has a length")
                    .parse()
                    .unwrap();
                if request.len() >= head + 4 + length {
                    return request[head + 4..head + 4 + length].to_vec();
                }
            }
            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(read, 0, "the request is cut");
            request.extend(&buffer[..read]);
        }
    }

    #[test]
    fn each_question_of_a_boot_names_the_same_tls_key_and_has_its_own_key() {
        let driver = Driver::start();
        let agent = driver.agent(Role::Sandbox);
        let spki = agent.tls.as_ref().unwrap().spki().to_string();
        assert_eq!(spki.len(), 2 * 91);
        // No start is under way: the agent asks again.
        let asks = [(); 2].map(|()| {
            assert!(agent.ask().is_err());
            driver.question()
        });
        let [(first, first_tls), (second, second_tls)] = asks;
        assert_ne!(first, second, "each question has its own key");
        assert_eq!(first_tls.as_ref(), Some(&spki));
        assert_eq!(second_tls, Some(spki));

        // The next boot has another TLS key.
        let again = driver.agent(Role::Sandbox);
        assert!(again.ask().is_err());
        assert_ne!(driver.question().1, first_tls);

        // The supervisor container has no relay.
        assert!(driver.agent(Role::Supervisor).ask().is_err());
        assert_eq!(driver.question().1, None);
    }

    #[test]
    fn a_part_with_a_relay_starts_its_child_behind_the_listener_of_the_relay() {
        let driver = Driver::start();
        let agent = driver.agent(Role::Sandbox);
        let (ca_pem, ca) = ca();
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let (token, started) = (path("files/token"), path("started"));
        let part = |listen: &str, key: &relay::Key| Manifest {
            generation: "1".to_string(),
            files: vec![wire::File {
                path: token.clone(),
                mode: 0o600,
                data: "a token".to_string(),
            }],
            env: BTreeMap::new(),
            argv: ["/bin/sh", "-c", r#"echo started > "$0""#, &started]
                .map(str::to_string)
                .to_vec(),
            // The agent does not wait for it: nothing listens there.
            wait_listen: Some(Listen {
                address: "127.0.0.1:1".parse().unwrap(),
                seconds: 0,
            }),
            relay: Some(wire::Relay {
                listen: listen.parse().unwrap(),
                host: "front.test".to_string(),
                port: 443,
                ca_pem: ca_pem.clone(),
                cert_pem: leaf(key.spki(), &ca),
            }),
        };
        let own = agent.tls.as_ref().unwrap();
        let no_child = |why: &str| {
            assert!(!Path::new(&token).exists(), "{why}");
            assert!(!Path::new(&started).exists(), "{why}");
        };

        // The certificate is for the key of another boot.
        let other = relay::Key::generate().unwrap();
        assert_eq!(
            agent.start(&mut part("127.0.0.1:0", &other)).unwrap_err(),
            "the relay: the client certificate is for another key than the TLS key of this agent"
        );
        no_child("another key");

        // Another socket has the address of the relay.
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = taken.local_addr().unwrap().to_string();
        let refused = agent.start(&mut part(&address, own)).unwrap_err();
        let listener = format!("the relay: the listener on {address}: ");
        assert!(refused.starts_with(&listener), "{refused}");
        no_child("no listener");

        // The agent of the supervisor container has no TLS key.
        let supervisor = driver.agent(Role::Supervisor);
        assert_eq!(
            supervisor.start(&mut part("127.0.0.1:0", own)).unwrap_err(),
            "the relay: this container has no TLS key"
        );
        no_child("no key");

        let (_child, relay) = agent.start(&mut part("127.0.0.1:0", own)).unwrap();
        let relay = relay.expect("the part has a relay");
        // The listener is there when the child starts.
        TcpStream::connect(relay.address()).unwrap();
        let begin = Instant::now();
        while !Path::new(&started).exists() {
            assert!(begin.elapsed() < LIMIT, "the child starts");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fs::read_to_string(&token).unwrap(), "a token");
    }
}
