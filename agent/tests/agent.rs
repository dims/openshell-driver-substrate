// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The agent binary against a driver that the test plays.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use wire::{File, Manifest, Request, Role, SecretKey};

/// The uid of the agent's actor.
const ACTOR: &str = "actor-1";

/// What the driver of the test holds for the agent.
#[derive(Clone)]
enum Holds {
    /// The part of the agent's container in the launch of a start.
    Part(Manifest),
    /// No start is under way: 404.
    NoStart,
    /// The driver has the report of the other container of the start: 409.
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
    /// The container that the driver makes its replies for. The agent of a
    /// test is the supervisor of `ACTOR`.
    to: Arc<Mutex<(&'static str, Role)>>,
    /// The holder of the key of the agent's container makes the replies.
    forges: Arc<Mutex<bool>>,
    /// The driver sends the box of its last reply again.
    repeats: Arc<Mutex<bool>>,
    /// The status that the driver gives a report in the place of 200.
    fails: Arc<Mutex<Option<&'static str>>>,
    requests: Receiver<Request>,
}

impl Driver {
    fn start(holds: Holds) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (key, agent) = (SecretKey::generate(), SecretKey::generate());
        let actor = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(actor.path(), format!("{ACTOR}\n")).unwrap();
        let made = rcgen::generate_simple_self_signed(["127.0.0.1".to_string()]).unwrap();
        let egress_ca = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(egress_ca.path(), made.cert.pem()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![made.cert.der().clone()],
                PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap(),
            )
            .unwrap();
        let tls = Arc::new(tls);
        let to = Arc::new(Mutex::new((ACTOR, Role::Supervisor)));
        let holds = Arc::new(Mutex::new(holds));
        let forges = Arc::new(Mutex::new(false));
        let repeats = Arc::new(Mutex::new(false));
        let fails = Arc::new(Mutex::new(None));
        let (seen, requests) = channel();
        let (own, container, now, forged) =
            (key.clone(), agent.clone(), holds.clone(), forges.clone());
        let (repeated, mut last, container_of) = (repeats.clone(), Vec::new(), to.clone());
        let failed = fails.clone();
        let given = Arc::new(Mutex::new(0));
        let gave = given.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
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
                    (Request::Ask { key, .. }, Holds::Part(part)) => {
                        let from = if *forged.lock().unwrap() {
                            &container
                        } else {
                            &own
                        };
                        if !*repeated.lock().unwrap() {
                            let (actor, role) = *container_of.lock().unwrap();
                            last = part.seal(actor, role, key, from);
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
            requests,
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

    /// Forget the requests that came, then wait until the agent sends none
    /// for longer than the time between two questions.
    fn quiet(&self) {
        while self.requests.recv_timeout(QUIET).is_ok() {}
    }
}

/// Longer than the time between two questions of an agent with no part.
const QUIET: Duration = Duration::from_millis(1500);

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

const LIMIT: Duration = Duration::from_secs(30);

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let begin = Instant::now();
    while !done() {
        assert!(begin.elapsed() < LIMIT, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A port where an agent can listen. The agent listens on each address, and
/// macOS refuses that for a port that a socket of another user has. A
/// listener on 127.0.0.1 gets such a port.
fn free_port() -> u16 {
    loop {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(_) => return port,
            Err(e) if e.kind() == ErrorKind::AddrInUse => {}
            Err(e) => panic!("a listener on port {port} of each address: {e}"),
        }
    }
}

/// The agent process, in a process group of its own with each child that
/// it starts.
struct Agent {
    process: Child,
    probe_port: u16,
    dir: tempfile::TempDir,
}

/// The agent binary as the template of `driver` starts it.
fn command(driver: &Driver, role: &str, probe_port: u16) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_openshell-substrate-agent"));
    command
        .arg(role)
        .args(["--endpoint", &format!("127.0.0.1:{}", driver.port)])
        .args(["--driver-key", &driver.key.public().to_string()])
        .arg("--actor-uid-file")
        .arg(driver.actor.path())
        .arg("--egress-ca-file")
        .arg(driver.egress_ca.path())
        .args(["--dns", "127.0.0.1:53"])
        .args(["--probe-port", &probe_port.to_string()])
        .env(wire::KEY_ENV, driver.agent.hex());
    // macOS makes a new socket close-on-exec in a second step. One that
    // another test makes during the fork would stay open in the agent, and a
    // listener of `free_port` there takes the probe requests of that test.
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

impl Agent {
    fn start(driver: &Driver, role: &str, more: &[&str]) -> Self {
        let probe_port = free_port();
        let mut command = command(driver, role, probe_port);
        command.args(more);
        Self::spawn(command, probe_port)
    }

    fn spawn(mut command: Command, probe_port: u16) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let process = command.process_group(0).spawn().unwrap();
        Self {
            process,
            probe_port,
            dir,
        }
    }

    /// One request of the wakeup probe: the status, or nothing while the
    /// agent does not listen yet.
    fn probe(&self) -> Option<u16> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.probe_port)).ok()?;
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: probe\r\n\r\n")
            .ok()?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).ok()?;
        answer.split(' ').nth(1)?.parse().ok()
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
            wait_listen: None,
            relay: None,
        }
    }

    fn token(&self) -> PathBuf {
        self.dir.path().join("files/token")
    }

    /// The process id of the child of `generation`, when the child wrote it.
    fn child(&self, generation: &str) -> Option<i32> {
        let written = std::fs::read_to_string(self.dir.path().join("child")).ok()?;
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

impl Drop for Agent {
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

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

#[test]
fn the_probe_gets_200_while_the_child_of_the_part_runs() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
    // No start is under way: the agent asks again, each time with a new key.
    let Request::Ask {
        key,
        workdir,
        tls_spki,
    } = driver.next()
    else {
        panic!("the first request is a question");
    };
    assert_eq!(workdir, None, "the workload starts in the other container");
    assert_eq!(tls_spki, None, "the supervisor container has no relay");
    let Request::Ask { key: again, .. } = driver.next() else {
        panic!("the second request is a question");
    };
    assert_ne!(again, key, "each question has its own key");
    // The answer waits for a child: Substrate asks again 1 ms after it.
    let begin = Instant::now();
    assert_eq!(agent.probe(), Some(503));
    assert!(begin.elapsed() >= Duration::from_millis(100));

    driver.hold(Holds::Part(agent.manifest("1")));
    agent.wake();
    let child = agent.running("1");
    assert_eq!(read(&agent.token()).unwrap(), "token 1");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&agent.token()), 0o600);
    assert_eq!(mode(agent.token().parent().unwrap()), 0o700);

    // The agent has its part: it asks no more.
    driver.quiet();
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
    while let Ok(request) = driver.requests.recv_timeout(QUIET) {
        assert_eq!(request, report);
    }
    assert_eq!(driver.given(), 1);
    assert_eq!(agent.child("2"), None);
}

// Linux gives no status of a child to a process that starts with the signal
// ignored.
#[cfg(target_os = "linux")]
#[test]
fn an_agent_whose_start_ignores_the_signal_of_a_child_gets_the_status_of_its_child() {
    let driver = Driver::start(Holds::NoStart);
    let probe_port = free_port();
    let mut command = command(&driver, "supervisor", probe_port);
    // SAFETY: signal is async-signal-safe and takes integers.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let agent = Agent::spawn(command, probe_port);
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
        let agent = Agent::start(&driver, "supervisor", &[]);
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
            assert!(driver.requests.recv_timeout(QUIET).is_err(), "{status}");
        }
    }
}

#[test]
fn an_agent_with_no_part_lets_the_wakeup_end_when_the_start_has_a_report() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
    driver.next();
    assert_eq!(agent.probe(), Some(503));

    driver.hold(Holds::Over);
    agent.wake();
    // It sends no report, and it asks no more: it takes no part.
    driver.hold(Holds::Part(agent.manifest("1")));
    while let Ok(request) = driver.requests.recv_timeout(QUIET) {
        assert!(matches!(request, Request::Ask { .. }), "{request:?}");
    }
    assert_eq!(agent.child("1"), None);
    assert_eq!(agent.probe(), Some(200));
}

// The agent reads the kernel's table of Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_part_that_waits_for_its_address_ends_when_the_start_has_a_report() {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use wire::Listen;

    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port());
    let mut manifest = agent.manifest("1");
    manifest.wait_listen = Some(Listen {
        address,
        seconds: 60,
    });
    driver.hold(Holds::Part(manifest));
    until("the agent has its part", || driver.given() == 1);

    // The other container has no child, so nothing will listen.
    driver.hold(Holds::Over);
    assert_eq!(
        driver.report(),
        Request::Failed {
            generation: Some("1".to_string()),
            text: format!(
                "the wait for {address} ended: 127.0.0.1:{} answered 409: ",
                driver.port
            ),
            code: None,
        }
    );
    agent.wake();
    assert_eq!(read(&agent.token()), None);
    assert_eq!(agent.child("1"), None);
}

// The agent reads the kernel's table of Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_part_that_waits_for_its_address_ends_when_nothing_listens_in_its_time() {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use wire::Listen;

    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port());
    let mut manifest = agent.manifest("1");
    manifest.wait_listen = Some(Listen {
        address,
        seconds: 1,
    });
    driver.hold(Holds::Part(manifest));
    // The child of the other container runs and does not listen.
    assert_eq!(
        driver.report(),
        Request::Failed {
            generation: Some("1".to_string()),
            text: format!("the wait for {address} ended: nothing listens there after 1 s"),
            code: None,
        }
    );
    agent.wake();
    assert_eq!(read(&agent.token()), None);
    assert_eq!(agent.child("1"), None);
}

#[test]
fn the_report_of_a_child_that_ended_names_its_exit_code() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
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

// The agent reads the kernel's table of Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_part_that_waits_for_its_address_gives_way_to_the_part_of_a_later_start() {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use wire::Listen;

    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port());
    let waits = |generation| {
        let mut manifest = agent.manifest(generation);
        manifest.wait_listen = Some(Listen {
            address,
            seconds: 60,
        });
        Holds::Part(manifest)
    };
    driver.hold(waits("1"));
    until("the agent has its part", || driver.given() == 1);

    // The first start ended, and the next one is a resume of this boot. The
    // agent asks again while it waits.
    driver.hold(waits("2"));
    until("the agent has the part of that start", || {
        driver.given() == 2
    });
    let _listener = TcpListener::bind(address).unwrap();
    agent.wake();
    agent.running("2");
    assert_eq!(read(&agent.token()).unwrap(), "token 2");
}

// The agent reads the kernel's table of Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_part_starts_when_the_address_of_its_manifest_listens() {
    use std::net::{Ipv4Addr, SocketAddrV4};

    use wire::Listen;

    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port());
    let mut manifest = agent.manifest("1");
    manifest.wait_listen = Some(Listen {
        address,
        seconds: 60,
    });
    driver.hold(Holds::Part(manifest));
    // The agent has its part and nothing listens: no file and no child.
    until("the agent has its part", || driver.given() == 1);
    driver.quiet();
    assert_eq!(agent.probe(), Some(503));
    assert_eq!(read(&agent.token()), None);
    assert_eq!(agent.child("1"), None);

    let _listener = TcpListener::bind(address).unwrap();
    agent.wake();
    agent.running("1");
    assert_eq!(read(&agent.token()).unwrap(), "token 1");
}

#[test]
fn the_key_of_the_container_stays_with_the_agent() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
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
    assert!(env.contains("GENERATION=1\n"), "{env}");
    assert!(!env.contains(wire::KEY_ENV), "{env}");
}

// Linux shows the environment of a process in `/proc`.
#[cfg(target_os = "linux")]
#[test]
fn another_process_of_the_user_does_not_read_the_key_of_the_container() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
    // The agent asks after its start.
    driver.next();
    let environ = format!("/proc/{}/environ", agent.process.id());
    let error = std::fs::read(&environ).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{environ}");
}

#[test]
fn an_agent_with_no_key_in_its_environment_does_not_start() {
    let driver = Driver::start(Holds::NoStart);
    for key in [None, Some("not a key")] {
        let mut command = command(&driver, "supervisor", free_port());
        command.env_remove(wire::KEY_ENV);
        if let Some(key) = key {
            command.env(wire::KEY_ENV, key);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{key:?}");
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(
            said.starts_with(&format!("agent: {}: ", wire::KEY_ENV)),
            "{said}"
        );
        assert!(!said.contains("not a key"), "{said}");
    }
}

#[test]
fn an_agent_with_no_uid_of_its_actor_does_not_start() {
    let driver = Driver::start(Holds::NoStart);
    let file = driver.actor.path();
    for text in [Some(""), Some("\n"), None] {
        match text {
            Some(text) => std::fs::write(file, text).unwrap(),
            None => std::fs::remove_file(file).unwrap(),
        }
        let output = command(&driver, "supervisor", free_port())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{text:?}");
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(
            said.starts_with(&format!("agent: {}", file.display())),
            "{said}"
        );
    }
}

/// The agent took no reply of the driver: it asks again, and it has no file
/// and no child.
fn took_nothing(agent: &Agent, driver: &Driver) {
    while driver.requests.try_recv().is_ok() {}
    for _ in 0..2 {
        agent.waking(driver);
    }
    assert_eq!(agent.probe(), Some(503));
    assert_eq!(read(&agent.token()), None);
}

/// The agent takes the part of generation 1. It starts one part in its
/// life, so it started none before.
fn takes_its_part(agent: &Agent, driver: &Driver) {
    driver.hold(Holds::Part(agent.manifest("1")));
    agent.wake();
    agent.running("1");
}

#[test]
fn a_reply_for_another_container_starts_nothing() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
    // The token of another actor was on the question, or the question was
    // in the box of the other container.
    for to in [("actor-2", Role::Supervisor), (ACTOR, Role::Sandbox)] {
        *driver.to.lock().unwrap() = to;
        driver.hold(Holds::Part(agent.manifest("0")));
        took_nothing(&agent, &driver);
    }

    *driver.to.lock().unwrap() = (ACTOR, Role::Supervisor);
    takes_its_part(&agent, &driver);
}

#[test]
fn a_reply_from_the_holder_of_the_key_of_the_container_starts_nothing() {
    let driver = Driver::start(Holds::NoStart);
    let agent = Agent::start(&driver, "supervisor", &[]);
    *driver.forges.lock().unwrap() = true;
    driver.hold(Holds::Part(agent.manifest("0")));
    took_nothing(&agent, &driver);

    *driver.forges.lock().unwrap() = false;
    takes_its_part(&agent, &driver);
}

#[test]
fn a_reply_to_the_question_of_another_boot_starts_nothing() {
    let driver = Driver::start(Holds::NoStart);
    let first = Agent::start(&driver, "supervisor", &[]);
    takes_its_part(&first, &driver);

    // The driver sends the box of that reply again: it is for this
    // container, and for the key of another question.
    *driver.repeats.lock().unwrap() = true;
    let agent = Agent::start(&driver, "supervisor", &[]);
    took_nothing(&agent, &driver);

    *driver.repeats.lock().unwrap() = false;
    takes_its_part(&agent, &driver);
}

#[test]
fn a_sandbox_container_that_does_not_start_as_root_reports_it() {
    // SAFETY: geteuid reads one value of the process.
    let euid = unsafe { libc::geteuid() };
    assert_ne!(euid, 0, "run the tests as another user than root");
    let driver = Driver::start(Holds::NoStart);
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let agent = Agent::start(
        &driver,
        "sandbox",
        &[
            "--uid",
            "1000",
            "--gid",
            "1000",
            "--resolver-file",
            &path("resolv.conf"),
            "--nameserver",
            "127.0.0.53",
            "--private-dir",
            &path("private"),
            "--public-dir",
            &path("public"),
            "--workdir",
            &path("sandbox"),
        ],
    );
    assert_eq!(
        driver.next(),
        Request::Failed {
            generation: None,
            text: format!(
                "the container starts as uid {euid}: Substrate did not apply the template's run_as_user"
            ),
            code: None,
        }
    );
    // The driver has the report: the wakeup can end.
    agent.wake();
    // It asks for nothing, and the phase changed nothing.
    assert!(
        driver
            .requests
            .recv_timeout(Duration::from_millis(500))
            .is_err()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
