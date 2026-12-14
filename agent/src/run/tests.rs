// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The boot of the agent after its root phase, against a driver that the
//! test plays. The agent of most tests is a process of its own: the test
//! executable, which runs `agent_process` only. No test here calls
//! `child::wait` or `child::collect`: they take the status of each child of
//! the test executable.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::net::TcpStream;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Instant;

use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use wire::File;

use super::*;
use crate::relay::testing::{ca, leaf};
use crate::relay::tests::{World, front, resolver};

#[path = "../../tests/support/probe.rs"]
mod probe;
#[path = "../../tests/support/quiet.rs"]
mod quiet;

/// The uid of the agent's actor.
const ACTOR: &str = "actor-1";

const LIMIT: Duration = Duration::from_secs(30);

/// The resolver of an agent that looks up no name: its driver is at an
/// address.
const NO_RESOLVER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 53);

/// The fixture of a test gives the agent process its arguments here, one on
/// each line. The child of that agent has the variable too: it holds no
/// secret.
const ARGS_ENV: &str = "AGENT_PROCESS_ARGS";

/// The name of `agent_process` in the test executable.
const ENTRY: &str = "run::tests::agent_process";

/// The agent process writes the port of its probe after this, on a line of
/// its own: the test executable writes its own lines too.
const PROBE_PORT: &str = "AGENT_PROBE=";

/// The fixture of one test starts the agent process with the signal of a
/// child ignored, and says so here.
#[cfg(target_os = "linux")]
const IGNORES_ENV: &str = "AGENT_PROCESS_IGNORES_SIGCHLD";

/// What the driver of the test holds for the agent.
#[derive(Clone)]
enum Holds {
    /// The part of the agent's container in the launch of a start. The
    /// driver signs the certificate of its relay for the key of each
    /// question.
    Part(Manifest),
    /// No start is under way: 404.
    NoStart,
    /// The driver has the report of the start: 409.
    Over,
}

struct Driver {
    port: u16,
    key: SecretKey,
    /// The key of the agent's container.
    agent: SecretKey,
    holds: Arc<Mutex<Holds>>,
    given: Arc<Mutex<usize>>,
    /// Where Substrate writes the uid of the agent's actor.
    actor: tempfile::NamedTempFile,
    /// Where Substrate writes the CA of its egress. The driver of the test
    /// has a certificate that signs itself.
    egress_ca: tempfile::NamedTempFile,
    /// The actor that the driver makes its replies for.
    to: Arc<Mutex<&'static str>>,
    /// The holder of the key of the agent's container makes the replies.
    forges: Arc<Mutex<bool>>,
    /// The driver sends the box of its last reply again.
    repeats: Arc<Mutex<bool>>,
    /// The status that the driver gives a report in the place of 200.
    fails: Arc<Mutex<Option<&'static str>>>,
    /// The front of the relay of each part, and the CA of its clients.
    world: Arc<World>,
    requests: Receiver<Request>,
}

impl Driver {
    fn start(holds: Holds) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (key, agent) = (SecretKey::generate(), SecretKey::generate());
        let actor = tempfile::NamedTempFile::new().unwrap();
        fs::write(actor.path(), format!("{ACTOR}\n")).unwrap();
        let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_string()]).unwrap();
        let egress_ca = tempfile::NamedTempFile::new().unwrap();
        fs::write(egress_ca.path(), made.cert.pem()).unwrap();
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
        let to = Arc::new(Mutex::new(ACTOR));
        let holds = Arc::new(Mutex::new(holds));
        let forges = Arc::new(Mutex::new(false));
        let repeats = Arc::new(Mutex::new(false));
        let fails = Arc::new(Mutex::new(None));
        let (seen, requests) = channel();
        let (own, container, now, forged) =
            (key.clone(), agent.clone(), holds.clone(), forges.clone());
        let (repeated, mut last, actor_of) = (repeats.clone(), Vec::new(), to.clone());
        let failed = fails.clone();
        let given = Arc::new(Mutex::new(0));
        let gave = given.clone();
        let world = Arc::new(World::new());
        let signs = world.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                // An agent that sends no whole request does not hold the
                // driver.
                stream.set_read_timeout(Some(LIMIT)).unwrap();
                let connection = ServerConnection::new(tls.clone()).unwrap();
                let mut stream = StreamOwned::new(connection, stream);
                // The agent of a test that ended sends no whole request.
                let Some(body) = read_body(&mut stream) else {
                    continue;
                };
                let (actor, request) = Request::open(&body, &container.public(), &own)
                    .expect("a request is in a box from the key of the container");
                let request = request.unwrap();
                assert_eq!(actor, ACTOR, "a request names the actor of the agent");
                let (status, body) = match (&request, now.lock().unwrap().clone()) {
                    (Request::Ask { key, tls_spki, .. }, Holds::Part(mut part)) => {
                        let from = if *forged.lock().unwrap() {
                            &container
                        } else {
                            &own
                        };
                        if !*repeated.lock().unwrap() {
                            let spki = tls_spki.as_deref().expect("a question names a TLS key");
                            part.relay.cert_pem = leaf(spki, &signs.ca);
                            last = part.seal(*actor_of.lock().unwrap(), key, from);
                        }
                        *gave.lock().unwrap() += 1;
                        ("200 OK", last.clone())
                    }
                    (Request::Ask { .. }, Holds::NoStart) => ("404 Not Found", Vec::new()),
                    (Request::Ask { .. }, Holds::Over) => ("409 Conflict", Vec::new()),
                    (Request::Failed { .. }, _) => {
                        (failed.lock().unwrap().unwrap_or("200 OK"), Vec::new())
                    }
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
                stream.flush().unwrap();
                // The test is over when nothing takes the request.
                let _ = seen.send(request);
            }
        });
        Self {
            port,
            key,
            agent,
            actor,
            egress_ca,
            to,
            holds,
            given,
            forges,
            repeats,
            fails,
            world,
            requests,
        }
    }

    /// An agent in the process of the test, after its start. Its files are
    /// in `private`.
    fn agent(&self, private: &Path) -> Agent {
        Agent {
            args: Args::parse(words(self, NO_RESOLVER, private)).unwrap(),
            key: self.agent.clone(),
            actor: ACTOR.to_string(),
            tls: relay::Key::generate().unwrap(),
            passes: Arc::default(),
        }
    }

    fn hold(&self, holds: Holds) {
        *self.holds.lock().unwrap() = holds;
    }

    /// The parts that the driver gave to the agent.
    fn given(&self) -> usize {
        *self.given.lock().unwrap()
    }

    /// The next request of the agent.
    fn next(&self) -> Request {
        self.requests
            .recv_timeout(LIMIT)
            .expect("the agent sends a request")
    }

    /// The key and the TLS key of the next question.
    fn question(&self) -> (wire::PublicKey, Option<String>) {
        match self.next() {
            Request::Ask { key, tls_spki, .. } => (key, tls_spki),
            failed @ Request::Failed { .. } => panic!("{failed:?}"),
        }
    }

    /// The next report of the agent.
    fn report(&self) -> Request {
        let begin = Instant::now();
        loop {
            if let report @ Request::Failed { .. } = self.next() {
                return report;
            }
            assert!(begin.elapsed() < LIMIT, "the agent sends a report");
        }
    }

    /// Each request that came or comes, until the agent sends none for
    /// longer than the time between two questions.
    fn quiet(&self, each: impl FnMut(Request)) {
        quiet::quiet(&self.requests, LIMIT, each).unwrap();
    }
}

/// The arguments of the agent, as the template of `driver` has them. The
/// kernel gives the port of the probe. No test runs the root phase: nothing
/// is at its paths, but for `private`, the directory of the agent's files.
fn words(driver: &Driver, resolver: SocketAddrV4, private: &Path) -> Vec<String> {
    [
        "--endpoint",
        &format!("127.0.0.1:{}", driver.port),
        "--driver-key",
        &driver.key.public().to_string(),
        "--actor-uid-file",
        driver.actor.path().to_str().unwrap(),
        "--egress-ca-file",
        driver.egress_ca.path().to_str().unwrap(),
        "--dns",
        &resolver.to_string(),
        "--probe-port",
        "0",
        "--uid",
        "1000",
        "--gid",
        "1000",
        "--resolver-file",
        "/no-root-phase/resolv.conf",
        "--nameserver",
        "127.0.0.53",
        "--private-dir",
        private.to_str().unwrap(),
        "--public-dir",
        "/no-root-phase/public",
        "--workdir",
        "/no-root-phase/workdir",
    ]
    .map(str::to_string)
    .to_vec()
}

fn read_body(stream: &mut impl Read) -> Option<Vec<u8>> {
    let mut request = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let head = request.windows(4).position(|end| end == b"\r\n\r\n");
        if let Some(head) = head {
            let length: usize = String::from_utf8_lossy(&request[..head])
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length: "))
                .expect("a request has a length")
                .parse()
                .unwrap();
            if request.len() >= head + 4 + length {
                return Some(request[head + 4..head + 4 + length].to_vec());
            }
        }
        let read = stream.read(&mut buffer).ok().filter(|read| *read != 0)?;
        request.extend(&buffer[..read]);
    }
}

/// A directory of the agent's files in `dir`, as the root phase leaves it:
/// for this user only, and open.
fn private(dir: &Path) -> (PathBuf, OwnedFd) {
    let private = dir.join("files");
    fs::DirBuilder::new().mode(0o700).create(&private).unwrap();
    let open = fs::File::open(&private).unwrap().into();
    (private, open)
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let begin = Instant::now();
    while !done() {
        assert!(begin.elapsed() < LIMIT, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A port of 127.0.0.1 for the relay of an agent process, which does not
/// tell the test where its relay listens. The port is free now, and nothing
/// keeps it: when another process takes it before the relay listens, the
/// test fails. The port is below the ones that the kernel gives to a socket
/// that names none, and the search begins at a port of this process, so
/// that is seldom.
fn free_port() -> u16 {
    let first = 20000 + u16::try_from(std::process::id() % 10000).unwrap();
    (first..32768)
        .find(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, *port)).is_ok())
        .expect("a port below 32768 is free")
}

/// The agent of a test: the boot after the root phase, in a process of its
/// own. The fixture of a test starts the test executable with this test
/// only. In each other run of the ignored tests it does nothing.
#[test]
#[ignore = "the agent process of the other tests"]
fn agent_process() {
    let Ok(words) = std::env::var(ARGS_ENV) else {
        return;
    };
    #[cfg(target_os = "linux")]
    if std::env::var_os(IGNORES_ENV).is_some() {
        // SAFETY: with no new action, sigaction writes the one of now.
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &raw mut now) };
        assert_eq!(
            now.sa_sigaction,
            libc::SIG_IGN,
            "the process starts with the signal ignored"
        );
    }
    let args = Args::parse(words.lines().map(str::to_string)).unwrap();
    let key = std::env::var(wire::KEY_ENV).unwrap().parse().unwrap();
    let actor = actor_uid(&args.actor_uid_file).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, args.probe_port)).unwrap();
    // The fixture reads the port that the kernel gave. A serial run of the
    // tests writes the name of this test first, with no end of the line.
    println!("\n{PROBE_PORT}{}", listener.local_addr().unwrap().port());
    // No phase: the fixture made the directory of the agent's files, and
    // the process stays in the directory of its start.
    let private = fs::File::open(&args.root.private).unwrap().into();
    let workdir = std::env::current_dir().unwrap();
    let workdir = workdir.to_str().unwrap().to_string();
    let phase = Ok(Prepared { workdir, private });
    let Err(e) = boot(args, key, actor, listener, phase);
    panic!("agent: {e}");
}

/// The test executable as the agent of `driver`: it runs `agent_process`
/// only.
fn command(driver: &Driver, resolver: SocketAddrV4, private: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", ENTRY, "--nocapture"])
        .env(ARGS_ENV, words(driver, resolver, private).join("\n"))
        .env(wire::KEY_ENV, driver.agent.hex())
        .stdout(Stdio::piped());
    // macOS makes a new socket close-on-exec in a second step. One that
    // another test makes during the fork would stay open in the agent, and a
    // listener there keeps its port after its test.
    #[cfg(target_vendor = "apple")]
    {
        // SAFETY: getdtablesize takes nothing and reads a limit.
        let limit = unsafe { libc::getdtablesize() };
        // SAFETY: fcntl is async-signal-safe and takes integers.
        unsafe {
            command.pre_exec(move || {
                for fd in 3..limit {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }
    }
    command
}

/// Each line that the process and its children write, when it comes. A
/// thread reads to the end of what they write: it is their standard output.
fn lines(process: &mut Child) -> Receiver<String> {
    let said = BufReader::new(process.stdout.take().unwrap());
    let (line, lines) = channel();
    std::thread::spawn(move || {
        for said in said.lines().map_while(Result::ok) {
            // The test can be over.
            let _ = line.send(said);
        }
    });
    lines
}

/// The agent process, in a process group of its own with each child that
/// it starts.
struct Process {
    process: Child,
    probe_port: u16,
    dir: tempfile::TempDir,
    /// The relay of a part of `manifest`. No test connects to its listener.
    relay: wire::Relay,
}

impl Process {
    fn start(driver: &Driver) -> Self {
        Self::spawn(driver, NO_RESOLVER, |_| {})
    }

    /// `change` gives the command of the process what a test adds.
    fn spawn(driver: &Driver, resolver: SocketAddrV4, change: impl FnOnce(&mut Command)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (private, _) = private(dir.path());
        let mut command = command(driver, resolver, &private);
        change(&mut command);
        let mut process = command.process_group(0).spawn().unwrap();
        let lines = lines(&mut process);
        // The value is there before the wait for the port: its drop ends
        // the group also when no port comes.
        let mut agent = Self {
            process,
            probe_port: 0,
            dir,
            relay: driver.world.manifest(443),
        };
        let begin = Instant::now();
        // Between the lines of the test executable about its one test.
        agent.probe_port = loop {
            let line = lines
                .recv_timeout(LIMIT.saturating_sub(begin.elapsed()))
                .expect("the agent process names the port of its probe");
            if let Some(port) = line.strip_prefix(PROBE_PORT) {
                break port.parse().unwrap();
            }
        };
        agent
    }

    /// One request of the wakeup probe: the status, or nothing while the
    /// agent does not listen yet.
    fn probe(&self) -> Option<u16> {
        probe::status(self.probe_port)
    }

    /// Ask as Substrate does at a wakeup: until the first 200.
    fn wake(&self) {
        until("the probe gets 200", || self.probe() == Some(200));
    }

    /// The next question to the driver in a wakeup that gets no 200.
    fn waking(&self, driver: &Driver) {
        let begin = Instant::now();
        loop {
            if let Ok(request) = driver.requests.try_recv() {
                assert!(matches!(request, Request::Ask { .. }), "{request:?}");
                return;
            }
            assert!(begin.elapsed() < LIMIT, "the agent sends a request");
            assert_ne!(self.probe(), Some(200));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn manifest(&self, generation: &str) -> Manifest {
        let path = |name: &str| self.dir.path().join(name).to_str().unwrap().to_string();
        Manifest {
            generation: generation.to_string(),
            files: vec![File {
                path: path("files/token"),
                mode: 0o600,
                data: format!("token {generation}"),
            }],
            env: BTreeMap::from([("GENERATION".to_string(), generation.to_string())]),
            // The child writes its process id and its generation.
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                r#"echo $$ $GENERATION > "$0"; exec sleep 600"#.to_string(),
                path("child"),
            ],
            relay: self.relay.clone(),
        }
    }

    /// The directory of the agent's files.
    fn private(&self) -> PathBuf {
        self.dir.path().join("files")
    }

    fn token(&self) -> PathBuf {
        self.private().join("token")
    }

    /// The process id of the child of `generation`, when the child wrote it.
    fn child(&self, generation: &str) -> Option<i32> {
        let written = fs::read_to_string(self.dir.path().join("child")).ok()?;
        let (pid, of) = written.trim_end().split_once(' ')?;
        (of == generation && written.ends_with('\n')).then(|| pid.parse().unwrap())
    }

    /// The child of `generation`. The probe does not wait for what a child
    /// writes.
    fn running(&self, generation: &str) -> i32 {
        until("the child writes its process id", || {
            self.child(generation).is_some()
        });
        let child = self.child(generation).unwrap();
        assert!(runs(child));
        child
    }
}

fn runs(pid: i32) -> bool {
    // SAFETY: kill with signal 0 only asks if the process is there.
    unsafe { libc::kill(pid, 0) == 0 }
}

impl Drop for Process {
    fn drop(&mut self) {
        let group = i32::try_from(self.process.id()).unwrap();
        // SAFETY: kill takes two integers. A negative id is a process group.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let _ = self.process.wait();
        // Again, for a child that the agent started during the first call.
        // SAFETY: as above.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
}

/// A child of the test executable. It ends at the drop, and only this one
/// process is collected: `waitpid(-1)` takes the status that another test
/// waits for.
struct Ends(Pid);

impl Drop for Ends {
    fn drop(&mut self) {
        // SAFETY: kill takes two integers. waitpid with no status waits for
        // this one process, which the signal ends.
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            libc::waitpid(self.0, std::ptr::null_mut(), 0);
        }
    }
}

fn read(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

#[test]
fn the_agent_process_does_nothing_in_a_run_with_no_fixture() {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", ENTRY])
        .env_remove(ARGS_ENV)
        .stdout(Stdio::piped());
    let mut process = command.spawn().unwrap();
    let lines = lines(&mut process);
    let begin = Instant::now();
    let mut said = String::new();
    // To the end of what the process writes, or to the limit.
    while let Ok(line) = lines.recv_timeout(LIMIT.saturating_sub(begin.elapsed())) {
        said += &format!("{line}\n");
    }
    // A process that did not end by itself has no result.
    let _ = process.kill();
    let _ = process.wait();
    assert!(said.contains("test result: ok. 1 passed"), "{said}");
}

#[test]
fn the_wait_for_a_quiet_sender_fails_at_its_limit_when_the_sender_does_not_stop() {
    // As an agent that asks again. The items have an end, so a wait with no
    // limit ends too.
    let (item, items) = channel();
    let sender = item.clone();
    std::thread::spawn(move || {
        for _ in 0..6 {
            if sender.send(()).is_err() {
                return;
            }
            std::thread::sleep(RETRY);
        }
    });
    let limit = 2 * quiet::QUIET;
    let begin = Instant::now();
    assert_eq!(
        quiet::quiet(&items, limit, |()| {}),
        Err("the sender does not stop in the limit")
    );
    assert!(begin.elapsed() <= limit);
    drop(item);
}

#[test]
fn a_sender_that_is_gone_is_not_a_quiet_sender() {
    let (item, items) = channel::<()>();
    drop(item);
    assert_eq!(
        quiet::quiet(&items, LIMIT, |()| {}),
        Err("the sender is gone")
    );
}

/// A peer of a probe on a port of this host. It takes one connection, reads
/// the request, and writes what `says` gives for each count from 0, with
/// `pause` between two of them, to the end of `says` or of the connection.
fn peer(pause: Duration, says: impl Fn(usize) -> Option<&'static [u8]> + Send + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        let mut request = [0; 512];
        let _ = stream.read(&mut request);
        let mut count = 0;
        while let Some(bytes) = says(count) {
            if stream.write_all(bytes).is_err() {
                return;
            }
            std::thread::sleep(pause);
            count += 1;
        }
    });
    port
}

#[test]
fn a_probe_of_the_tests_takes_the_status_line_only_and_ends_at_its_limit() {
    let pause = Duration::from_millis(250);
    // Each peer sends for 15 s at most: a probe that reads to the end of
    // the connection takes that long.
    let goes_on = |first: &'static [u8], then: &'static [u8]| {
        peer(pause, move |count| {
            (count < 60).then_some(if count == 0 { first } else { then })
        })
    };

    // A status line, and bytes after it with no end.
    let begin = Instant::now();
    assert_eq!(
        probe::status(goes_on(b"HTTP/1.1 503 Error\r\n", b"x")),
        Some(503)
    );
    assert!(begin.elapsed() < probe::LIMIT);

    // No end of a line in 64 bytes.
    let begin = Instant::now();
    assert_eq!(probe::status(goes_on(&[b'x'; 64], b"x")), None);
    assert!(begin.elapsed() < probe::LIMIT);

    // A byte each 250 ms, with no end of a line: each read gets one, and
    // the limit is for all of them.
    let begin = Instant::now();
    assert_eq!(probe::status(goes_on(b"x", b"x")), None);
    assert!(begin.elapsed() < probe::LIMIT + Duration::from_secs(2));
}

// A serial run of the tests, with one test thread or on a host with one
// processor, writes the name of a test before the test runs. The agent
// process has the setting of the run that starts it.
#[test]
fn the_agent_process_of_a_serial_run_of_the_tests_takes_its_part() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::spawn(&driver, NO_RESOLVER, |command| {
        command.env("RUST_TEST_THREADS", "1");
    });
    takes_its_part(&agent, &driver);
}

#[test]
fn a_manifest_with_a_file_that_is_not_its_own_in_the_directory_of_the_agent_writes_nothing() {
    let driver = Driver::start(Holds::NoStart);
    let dir = tempfile::tempdir().unwrap();
    let (private, open) = private(dir.path());
    let agent = driver.agent(&private);
    let at = |name: &str| format!("{}/{name}", private.display());
    let outside = |path: String| {
        let refused = format!("{path}: the file is not directly in {}", private.display());
        (vec![path], refused)
    };
    let taken = |first: &str, second: &str| {
        let refused = format!(
            "{}: another file of the manifest takes the name {second} or {second}.new",
            at(second)
        );
        (vec![at(first), at(second)], refused)
    };
    let started = dir.path().join("started");
    for (paths, refused) in [
        outside(dir.path().join("token").to_str().unwrap().to_string()),
        outside(at("in/token")),
        outside(at("../token")),
        outside(at("..")),
        outside(at(".")),
        outside(at("")),
        outside(private.to_str().unwrap().to_string()),
        outside(format!("{}.new/token", private.display())),
        outside("token".to_string()),
        taken("token", "token"),
        taken("token", "token.new"),
        taken("token.new", "token"),
    ] {
        // A file of the agent comes first.
        let files = [at("first")].into_iter().chain(paths).map(|path| File {
            path,
            mode: 0o600,
            data: "x".to_string(),
        });
        let part = Manifest {
            generation: "1".to_string(),
            files: files.collect(),
            env: BTreeMap::new(),
            argv: ["/bin/sh", "-c", r#"echo started > "$0""#]
                .map(str::to_string)
                .into_iter()
                .chain([started.to_str().unwrap().to_string()])
                .collect(),
            relay: wire::Relay {
                cert_pem: leaf(agent.tls.spki(), &driver.world.ca),
                ..driver.world.manifest(443)
            },
        };
        let mut files = Files {
            dir: open.as_fd(),
            staged: Vec::new(),
        };
        assert_eq!(agent.start(&part, &mut files).unwrap_err(), refused);
        assert!(files.staged.is_empty(), "{refused}");
        assert_eq!(fs::read_dir(&private).unwrap().count(), 0, "{refused}");
        // The directory of the agent's files only: no other file, no other
        // directory, and no child.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "{refused}");
    }
}

#[test]
fn the_agent_writes_a_new_file_only_and_removes_what_it_began() {
    let dir = tempfile::tempdir().unwrap();
    let (private, open) = private(dir.path());
    let mut files = Files {
        dir: open.as_fd(),
        staged: Vec::new(),
    };
    let file = File {
        path: "/no/path/of/the/agent".to_string(),
        mode: 0o600,
        data: "of the agent".to_string(),
    };
    files.write("token", &file).unwrap();
    assert_eq!(read(&private.join("token")).unwrap(), "of the agent");
    let mode = fs::metadata(private.join("token")).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);
    assert!(!private.join("token.new").exists());

    // Something has the name that a file has while the agent writes it.
    let kept = dir.path().join("kept");
    fs::write(&kept, "not of the agent").unwrap();
    fs::write(private.join("file.new"), "not of the agent").unwrap();
    std::os::unix::fs::symlink(&kept, private.join("link.new")).unwrap();
    for name in ["file", "link"] {
        let refused = files.write(name, &file).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::AlreadyExists, "{name}");
    }
    assert_eq!(read(&private.join("file.new")).unwrap(), "not of the agent");
    assert_eq!(read(&kept).unwrap(), "not of the agent");

    // Each name that the agent reserved goes, also one that it did not
    // write, and not what a link names.
    files.remove();
    assert_eq!(fs::read_dir(&private).unwrap().count(), 0);
    assert_eq!(read(&kept).unwrap(), "not of the agent");
}

#[test]
fn a_file_outside_the_directory_of_the_agent_stays_when_a_manifest_names_it() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    let outside = agent.dir.path().join("outside");
    let outside = outside.to_str().unwrap();
    let files = [outside.to_string(), format!("{outside}.new")];
    for file in &files {
        fs::write(file, "not of the agent").unwrap();
    }
    let mut manifest = agent.manifest("1");
    manifest.files.push(File {
        path: outside.to_string(),
        mode: 0o600,
        data: "of the agent".to_string(),
    });
    driver.hold(Holds::Part(manifest));
    // The report comes after the agent removed its files.
    assert_eq!(
        driver.report(),
        Request::Failed {
            generation: Some("1".to_string()),
            text: format!(
                "{outside}: the file is not directly in {}",
                agent.private().display()
            ),
            code: None,
        }
    );
    for file in &files {
        assert_eq!(read(Path::new(file)).unwrap(), "not of the agent");
    }
    assert_eq!(read(&agent.token()), None);
    assert_eq!(agent.child("1"), None);
}

#[test]
fn the_agent_removes_its_files_from_the_directory_that_it_has_open() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    let (away, other) = (
        agent.dir.path().join("away"),
        agent.dir.path().join("other"),
    );
    fs::create_dir(&other).unwrap();
    let files = [other.join("token"), other.join("token.new")];
    for file in &files {
        fs::write(file, "not of the agent").unwrap();
    }
    // As a workload that can write the directory: another directory gets
    // its name.
    let mut manifest = agent.manifest("1");
    manifest.argv = ["/bin/sh", "-c", r#"mv "$0" "$1" && ln -s "$2" "$0""#]
        .map(str::to_string)
        .into_iter()
        .chain(
            [agent.private(), away.clone(), other.clone()]
                .map(|dir| dir.to_str().unwrap().to_string()),
        )
        .collect();
    driver.hold(Holds::Part(manifest));
    assert_eq!(
        driver.report(),
        Request::Failed {
            generation: Some("1".to_string()),
            text: "the child ended (exit status: 0)".to_string(),
            code: Some(0),
        }
    );
    assert_eq!(fs::read_link(agent.private()).unwrap(), other);
    assert_eq!(fs::read_dir(&away).unwrap().count(), 0);
    for file in &files {
        assert_eq!(read(file).unwrap(), "not of the agent");
    }
}

#[test]
fn a_file_that_the_agent_did_not_complete_goes_and_one_that_it_did_not_begin_stays() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    // A directory has the name of the first file: the file gets its name
    // while the agent writes it, and no more.
    fs::create_dir(agent.token()).unwrap();
    let later = [
        agent.private().join("later"),
        agent.private().join("later.new"),
    ];
    for file in &later {
        fs::write(file, "not of this start").unwrap();
    }
    let mut manifest = agent.manifest("1");
    manifest.files.push(File {
        path: later[0].to_str().unwrap().to_string(),
        mode: 0o600,
        data: "of this start".to_string(),
    });
    driver.hold(Holds::Part(manifest));
    let Request::Failed {
        generation,
        text,
        code,
    } = driver.report()
    else {
        panic!("a report");
    };
    assert_eq!((generation.as_deref(), code), (Some("1"), None));
    let token = format!("{}: ", agent.token().display());
    assert!(text.starts_with(&token), "{text}");
    assert!(agent.token().is_dir());
    assert!(!agent.private().join("token.new").exists());
    for file in &later {
        assert_eq!(read(file).unwrap(), "not of this start");
    }
    assert_eq!(agent.child("1"), None);
}

#[test]
fn each_question_of_a_boot_names_the_same_tls_key_and_has_its_own_key() {
    let driver = Driver::start(Holds::NoStart);
    let no_phase = Path::new("/no-root-phase/private");
    let agent = driver.agent(no_phase);
    let spki = agent.tls.spki().to_string();
    assert_eq!(spki.len(), 2 * 91);
    // No start is under way: the agent asks again.
    let asks = [(); 2].map(|()| {
        assert!(agent.ask("/sandbox").is_err());
        driver.question()
    });
    let [(first, first_tls), (second, second_tls)] = asks;
    assert_ne!(first, second, "each question has its own key");
    assert_eq!(first_tls.as_ref(), Some(&spki));
    assert_eq!(second_tls, Some(spki));

    // The next boot has another TLS key.
    let again = driver.agent(no_phase);
    assert!(again.ask("/sandbox").is_err());
    assert_ne!(driver.question().1, first_tls);
}

#[test]
fn a_part_starts_its_child_behind_the_listener_of_its_relay() {
    let driver = Driver::start(Holds::NoStart);
    let (ca_pem, ca) = ca();
    let dir = tempfile::tempdir().unwrap();
    let (private, open) = private(dir.path());
    let agent = driver.agent(&private);
    let start = |part: &Manifest| {
        let mut files = Files {
            dir: open.as_fd(),
            staged: Vec::new(),
        };
        agent.start(part, &mut files)
    };
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let (token, started) = (path("files/token"), path("started"));
    let part = |listen: &str, key: &relay::Key| Manifest {
        generation: "1".to_string(),
        files: vec![File {
            path: token.clone(),
            mode: 0o600,
            data: "a token".to_string(),
        }],
        env: BTreeMap::new(),
        argv: ["/bin/sh", "-c", r#"echo started > "$0""#, &started]
            .map(str::to_string)
            .to_vec(),
        relay: wire::Relay {
            listen: listen.parse().unwrap(),
            host: "front.test".to_string(),
            port: 443,
            ca_pem: ca_pem.clone(),
            cert_pem: leaf(key.spki(), &ca),
        },
    };
    let no_child = |why: &str| {
        assert!(!Path::new(&token).exists(), "{why}");
        assert!(!Path::new(&started).exists(), "{why}");
    };

    // The certificate is for the key of another boot.
    let other = relay::Key::generate().unwrap();
    assert_eq!(
        start(&part("127.0.0.1:0", &other)).unwrap_err(),
        "the relay: the client certificate is for another key than the TLS key of this agent"
    );
    no_child("another key");

    // Another socket has the address of the relay.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = taken.local_addr().unwrap().to_string();
    let refused = start(&part(&address, &agent.tls)).unwrap_err();
    let listener = format!("the relay: the listener on {address}: ");
    assert!(refused.starts_with(&listener), "{refused}");
    no_child("no listener");

    let (child, relay) = start(&part("127.0.0.1:0", &agent.tls)).unwrap();
    let _child = Ends(child);
    // The listener is there when the child starts.
    TcpStream::connect(relay.address()).unwrap();
    let begin = Instant::now();
    while !Path::new(&started).exists() {
        assert!(begin.elapsed() < LIMIT, "the child starts");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read_to_string(&token).unwrap(), "a token");
}

#[test]
fn the_probe_gets_200_while_the_child_of_the_part_runs() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    // No start is under way: the agent asks again, each time with a new key.
    let Request::Ask {
        key,
        workdir,
        tls_spki,
    } = driver.next()
    else {
        panic!("the first request is a question");
    };
    let started_in = std::env::current_dir().unwrap();
    assert_eq!(workdir.as_deref(), started_in.to_str());
    let tls_spki = tls_spki.expect("a question names the key of a TLS client");
    let (again, same) = driver.question();
    assert_ne!(again, key, "each question has its own key");
    assert_eq!(same, Some(tls_spki), "a boot has one TLS key");
    // The answer waits for a child: Substrate asks again 1 ms after it.
    let begin = Instant::now();
    assert_eq!(agent.probe(), Some(503));
    assert!(begin.elapsed() >= Duration::from_millis(100));

    driver.hold(Holds::Part(agent.manifest("1")));
    agent.wake();
    let child = agent.running("1");
    assert_eq!(read(&agent.token()).unwrap(), "token 1");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&agent.token()), 0o600);

    // The agent has its part: it asks no more.
    driver.quiet(|_| {});
    assert_eq!(agent.probe(), Some(200));

    // The child ends: the files go, and the probe gets no 200 while the
    // driver does not have the report.
    driver.hold(Holds::Part(agent.manifest("2")));
    *driver.fails.lock().unwrap() = Some("500 Internal Server Error");
    // SAFETY: kill takes two integers.
    unsafe { libc::kill(child, libc::SIGKILL) };
    let report = Request::Failed {
        generation: Some("1".to_string()),
        text: "the child ended (signal: 9 (SIGKILL))".to_string(),
        code: None,
    };
    assert_eq!(driver.next(), report);
    assert_eq!(read(&agent.token()), None);
    assert_eq!(agent.probe(), Some(503));
    // The driver takes the report: the wakeup can end.
    *driver.fails.lock().unwrap() = None;
    agent.wake();
    // An agent starts one part in its life: it asks no more.
    driver.quiet(|request| assert_eq!(request, report));
    assert_eq!(driver.given(), 1);
    assert_eq!(agent.child("2"), None);
}

// Linux gives no status of a child to a process that starts with the signal
// ignored.
#[cfg(target_os = "linux")]
#[test]
fn an_agent_whose_start_ignores_the_signal_of_a_child_gets_the_status_of_its_child() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::spawn(&driver, NO_RESOLVER, |command| {
        command.env(IGNORES_ENV, "1");
        // SAFETY: signal is async-signal-safe and takes integers.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGCHLD, libc::SIG_IGN);
                Ok(())
            });
        }
    });
    takes_its_part(&agent, &driver);
    // SAFETY: kill takes two integers.
    unsafe { libc::kill(agent.child("1").unwrap(), libc::SIGKILL) };
    assert_eq!(
        driver.report(),
        Request::Failed {
            generation: Some("1".to_string()),
            text: "the child ended (signal: 9 (SIGKILL))".to_string(),
            code: None,
        }
    );
}

#[test]
fn a_report_goes_again_soon_when_the_driver_had_a_fault_and_not_when_it_refused() {
    for (status, soon) in [
        ("500 Internal Server Error", true),
        ("403 Forbidden", false),
    ] {
        let driver = Driver::start(Holds::NoStart);
        *driver.fails.lock().unwrap() = Some(status);
        let agent = Process::start(&driver);
        takes_its_part(&agent, &driver);
        // SAFETY: kill takes two integers.
        unsafe { libc::kill(agent.child("1").unwrap(), libc::SIGKILL) };
        let first = driver.report();
        assert_eq!(agent.probe(), Some(503), "{status}");
        // The next report after one that the driver took or refused comes
        // 30 s later.
        if soon {
            let begin = Instant::now();
            assert_eq!(driver.report(), first);
            assert!(begin.elapsed() < Duration::from_secs(10), "{status}");
        } else {
            driver.quiet(|request| panic!("{status}: {request:?}"));
        }
    }
}

#[test]
fn an_agent_with_no_part_lets_the_wakeup_end_when_the_start_has_a_report() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    driver.next();
    assert_eq!(agent.probe(), Some(503));

    driver.hold(Holds::Over);
    agent.wake();
    // It sends no report, and it asks no more: it takes no part.
    driver.hold(Holds::Part(agent.manifest("1")));
    driver.quiet(|request| assert!(matches!(request, Request::Ask { .. }), "{request:?}"));
    assert_eq!(agent.child("1"), None);
    assert_eq!(agent.probe(), Some(200));
}

#[test]
fn the_report_of_a_child_that_ended_names_its_exit_code() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    let mut manifest = agent.manifest("1");
    manifest.argv = ["/bin/sh", "-c", "exit 78"].map(str::to_string).to_vec();
    driver.hold(Holds::Part(manifest));
    assert_eq!(
        driver.report(),
        Request::Failed {
            generation: Some("1".to_string()),
            text: "the child ended (exit status: 78)".to_string(),
            code: Some(78),
        }
    );
}

#[test]
fn the_relay_of_a_part_takes_connections_while_the_child_runs() {
    let driver = Driver::start(Holds::NoStart);
    // The front gives back each byte that comes.
    let (port, _) = front(&driver.world.front, |mut stream| {
        let mut chunk = [0; 512];
        while let Ok(count @ 1..) = stream.read(&mut chunk) {
            stream.write_all(&chunk[..count]).unwrap();
        }
    });
    let (resolver, _) = resolver();
    let agent = Process::spawn(&driver, resolver, |_| {});

    let listen = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port());
    let mut manifest = agent.manifest("1");
    manifest.relay = wire::Relay {
        listen,
        ..driver.world.manifest(port)
    };
    driver.hold(Holds::Part(manifest));
    agent.wake();
    let child = agent.running("1");

    // The front takes a client with a certificate of the CA only: the
    // process has the key that its question named.
    let mut runtime = TcpStream::connect(listen).unwrap();
    runtime.set_read_timeout(Some(LIMIT)).unwrap();
    runtime.write_all(b"OSRP").unwrap();
    let mut reply = [0; 4];
    runtime.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"OSRP");
    drop(runtime);

    // The relay goes with the child, before the report.
    // SAFETY: kill takes two integers.
    unsafe { libc::kill(child, libc::SIGKILL) };
    assert_eq!(
        driver.report(),
        Request::Failed {
            generation: Some("1".to_string()),
            text: "the child ended (signal: 9 (SIGKILL))".to_string(),
            code: None,
        }
    );
    let refused = TcpStream::connect(listen).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::ConnectionRefused);
}

#[test]
fn the_key_of_the_container_stays_with_the_agent() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    let written = agent.dir.path().join("env");
    let mut manifest = agent.manifest("1");
    manifest.argv = [
        "/bin/sh",
        "-c",
        r#"env > "$0.new"; mv "$0.new" "$0"; exec sleep 600"#,
    ]
    .map(str::to_string)
    .into_iter()
    .chain([written.to_str().unwrap().to_string()])
    .collect();
    driver.hold(Holds::Part(manifest));
    agent.wake();
    until("the child writes its environment", || written.exists());
    let env = read(&written).unwrap();
    // Not the text of the environment: it holds the key then.
    assert!(!env.contains(wire::KEY_ENV), "the child has the key");
    assert!(env.contains("GENERATION=1\n"));
}

// Linux shows the environment of a process in `/proc`.
#[cfg(target_os = "linux")]
#[test]
fn another_process_of_the_user_does_not_read_the_key_of_the_container() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    // The agent asks after its start.
    driver.next();
    let environ = format!("/proc/{}/environ", agent.process.id());
    // Not the text of the file: it holds the key.
    let read = fs::read(&environ).map(|_| "the environment");
    assert_eq!(
        read.map_err(|e| e.kind()),
        Err(ErrorKind::PermissionDenied),
        "{environ}"
    );
}

/// The agent took no reply of the driver: it asks again, and it has no file
/// and no child.
fn took_nothing(agent: &Process, driver: &Driver) {
    while driver.requests.try_recv().is_ok() {}
    for _ in 0..2 {
        agent.waking(driver);
    }
    assert_eq!(agent.probe(), Some(503));
    assert_eq!(read(&agent.token()), None);
}

/// The agent takes the part of generation 1. It starts one part in its
/// life, so it started none before.
fn takes_its_part(agent: &Process, driver: &Driver) {
    driver.hold(Holds::Part(agent.manifest("1")));
    agent.wake();
    agent.running("1");
}

#[test]
fn a_reply_for_another_actor_starts_nothing() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    // The token of another actor was on the question.
    *driver.to.lock().unwrap() = "actor-2";
    driver.hold(Holds::Part(agent.manifest("0")));
    took_nothing(&agent, &driver);

    *driver.to.lock().unwrap() = ACTOR;
    takes_its_part(&agent, &driver);
}

#[test]
fn a_reply_from_the_holder_of_the_key_of_the_container_starts_nothing() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Process::start(&driver);
    *driver.forges.lock().unwrap() = true;
    driver.hold(Holds::Part(agent.manifest("0")));
    took_nothing(&agent, &driver);

    *driver.forges.lock().unwrap() = false;
    takes_its_part(&agent, &driver);
}

#[test]
fn a_reply_to_the_question_of_another_boot_starts_nothing() {
    let driver = Driver::start(Holds::NoStart);
    let first = Process::start(&driver);
    takes_its_part(&first, &driver);

    // The driver sends the box of that reply again: it is for this
    // container, and for the key of another question.
    *driver.repeats.lock().unwrap() = true;
    let agent = Process::start(&driver);
    took_nothing(&agent, &driver);

    *driver.repeats.lock().unwrap() = false;
    takes_its_part(&agent, &driver);
}
