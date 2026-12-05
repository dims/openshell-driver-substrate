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

use wire::{File, Manifest, Reply, Request, Role, SecretKey};

/// The uid of the agent's actor.
const ACTOR: &str = "actor-1";

/// What the driver of the test holds for the agent.
#[derive(Clone)]
enum Holds {
    /// This generation: `run` to an agent that has another one, `keep` to
    /// one that has it.
    Generation(Manifest),
    /// `keep` for this generation, whatever the agent has.
    Keep(String),
    /// Nothing yet.
    Wait,
    /// No start is under way, and the agent has not the generation of the
    /// last one: 404.
    NoStart,
}

struct Driver {
    port: u16,
    key: SecretKey,
    /// The key of the agent's container.
    agent: SecretKey,
    holds: Arc<Mutex<Holds>>,
    /// Where Substrate writes the uid of the agent's actor.
    actor: tempfile::NamedTempFile,
    /// The container that the driver makes its replies for. The agent of a
    /// test is the supervisor of `ACTOR`.
    to: Arc<Mutex<(&'static str, Role)>>,
    /// The holder of the key of the agent's container makes the replies.
    forges: Arc<Mutex<bool>>,
    /// The driver sends the box of its last reply again.
    repeats: Arc<Mutex<bool>>,
    requests: Receiver<Request>,
}

impl Driver {
    fn start(holds: Holds) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (key, agent) = (SecretKey::generate(), SecretKey::generate());
        let actor = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(actor.path(), format!("{ACTOR}\n")).unwrap();
        let to = Arc::new(Mutex::new((ACTOR, Role::Supervisor)));
        let holds = Arc::new(Mutex::new(holds));
        let forges = Arc::new(Mutex::new(false));
        let repeats = Arc::new(Mutex::new(false));
        let (seen, requests) = channel();
        let (own, container, now, forged) =
            (key.clone(), agent.clone(), holds.clone(), forges.clone());
        let (repeated, mut last, container_of) = (repeats.clone(), Vec::new(), to.clone());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                // The agent of a test that ended sends no whole request.
                let Some(body) = read_body(&mut stream) else {
                    continue;
                };
                let (actor, request) = Request::open(&body, &container.public(), &own)
                    .expect("a request is in a box from the key of the container");
                let request = request.unwrap();
                assert_eq!(actor, ACTOR, "a request names the actor of the agent");
                let reply = match &request {
                    Request::Failed { .. } => None,
                    Request::Ask { have, .. } => match now.lock().unwrap().clone() {
                        Holds::Keep(generation) => Some(Reply::Keep(generation)),
                        Holds::Wait => Some(Reply::Wait),
                        Holds::Generation(manifest) => {
                            Some(if have.as_ref() == Some(&manifest.generation) {
                                Reply::Keep(manifest.generation)
                            } else {
                                Reply::Run(manifest)
                            })
                        }
                        Holds::NoStart => None,
                    },
                };
                let (status, body) = match (&request, reply) {
                    (Request::Ask { key, .. }, Some(reply)) => {
                        let from = if *forged.lock().unwrap() {
                            &container
                        } else {
                            &own
                        };
                        if !*repeated.lock().unwrap() {
                            let (actor, role) = *container_of.lock().unwrap();
                            last = reply.seal(actor, role, key, from);
                        }
                        ("200 OK", last.clone())
                    }
                    (Request::Ask { .. }, None) => ("404 Not Found", Vec::new()),
                    (Request::Failed { .. }, _) => ("200 OK", Vec::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
                // The test is over when nothing takes the request.
                let _ = seen.send(request);
            }
        });
        Self {
            port,
            key,
            agent,
            actor,
            to,
            holds,
            forges,
            repeats,
            requests,
        }
    }

    fn hold(&self, holds: Holds) {
        *self.holds.lock().unwrap() = holds;
    }

    /// The next request of the agent.
    fn next(&self) -> Request {
        self.requests
            .recv_timeout(LIMIT)
            .expect("the agent sends a request")
    }

    /// The generation in the next question of the agent.
    fn next_have(&self) -> Option<String> {
        loop {
            if let Request::Ask { have, .. } = self.next() {
                return have;
            }
        }
    }
}

fn read_body(stream: &mut TcpStream) -> Option<Vec<u8>> {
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
        let dir = tempfile::tempdir().unwrap();
        let probe_port = free_port();
        let process = command(driver, role, probe_port)
            .args(more)
            .process_group(0)
            .spawn()
            .unwrap();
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

    /// The next request to the driver in a wakeup that gets no 200.
    fn waking(&self, driver: &Driver) -> Request {
        let begin = Instant::now();
        loop {
            if let Ok(request) = driver.requests.try_recv() {
                return request;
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
            stop_grace_secs: 5,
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

    /// The child of `generation`. The gate does not wait for what a child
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
fn the_container_runs_what_the_driver_holds_before_the_probe_gets_200() {
    let driver = Driver::start(Holds::Wait);
    let agent = Agent::start(&driver, "supervisor", &[]);
    let Request::Ask { have, key } = driver.next() else {
        panic!("the first request is a question");
    };
    assert_eq!(have, None);
    assert_eq!(driver.next_have(), None);
    assert_eq!(agent.probe(), Some(503));

    // The first generation. The gate opens on `keep`: the agent asks again
    // when the child runs.
    driver.hold(Holds::Generation(agent.manifest("1")));
    until("the agent has generation 1", || {
        driver.next_have().as_deref() == Some("1")
    });
    agent.wake();
    let first = agent.running("1");
    assert_eq!(read(&agent.token()).unwrap(), "token 1");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&agent.token()), 0o600);
    assert_eq!(mode(agent.token().parent().unwrap()), 0o700);

    // The next wakeup with the same generation: the child stays.
    while driver.requests.try_recv().is_ok() {}
    agent.wake();
    let Request::Ask { have, key: again } = driver.next() else {
        panic!("a wakeup is a question");
    };
    assert_eq!(have.as_deref(), Some("1"));
    assert_ne!(again, key, "each question has its own key");
    assert_eq!(agent.child("1"), Some(first));
    assert!(runs(first));

    // A wakeup with a new generation: a new child and new files.
    driver.hold(Holds::Generation(agent.manifest("2")));
    agent.wake();
    let second = agent.running("2");
    assert!(!runs(first));
    assert_eq!(read(&agent.token()).unwrap(), "token 2");

    // The child ends: the files go, and the driver gets a report.
    while driver.requests.try_recv().is_ok() {}
    // SAFETY: kill takes two integers.
    unsafe { libc::kill(second, libc::SIGKILL) };
    assert_eq!(
        driver.next(),
        Request::Failed {
            generation: Some("2".to_string()),
            text: "the child ended (signal: 9 (SIGKILL))".to_string(),
        }
    );
    assert_eq!(read(&agent.token()), None);
    // No wakeup: the agent asks nothing.
    assert!(
        driver
            .requests
            .recv_timeout(Duration::from_millis(500))
            .is_err()
    );
    // The next wakeup: the agent has no generation and gets the one of the driver.
    agent.wake();
    assert_eq!(driver.next_have(), None);
    until("a new child of generation 2 runs", || {
        agent.child("2").is_some_and(|child| child != second)
    });
    let third = agent.running("2");

    // The driver holds nothing for the role yet: the old child stops at once.
    driver.hold(Holds::Wait);
    assert_eq!(agent.probe(), Some(503));
    until("the child of generation 2 stops", || !runs(third));
    until("its files go", || read(&agent.token()).is_none());
    assert_eq!(agent.probe(), Some(503));
    driver.hold(Holds::Generation(agent.manifest("3")));
    agent.wake();
    agent.running("3");
}

#[test]
fn a_request_that_no_wakeup_sent_leaves_nothing_for_the_next_wakeup() {
    let driver = Driver::start(Holds::Wait);
    let agent = Agent::start(&driver, "supervisor", &[]);
    driver.hold(Holds::Generation(agent.manifest("1")));
    agent.wake();
    let first = agent.running("1");

    // Somebody asks the probe while the driver holds generation 1.
    while driver.requests.try_recv().is_ok() {}
    agent.probe();
    assert_eq!(driver.next_have().as_deref(), Some("1"));

    // The 200 of the next wakeup comes after the change to generation 2.
    driver.hold(Holds::Generation(agent.manifest("2")));
    agent.wake();
    assert!(!runs(first));
    agent.running("2");
}

#[test]
fn a_child_that_ends_in_a_wakeup_is_reported_before_the_next_question() {
    let driver = Driver::start(Holds::Wait);
    let agent = Agent::start(&driver, "supervisor", &[]);
    driver.hold(Holds::Generation(agent.manifest("1")));
    agent.wake();
    let child = agent.running("1");

    // A wakeup that does not end: the agent opens no reply.
    *driver.forges.lock().unwrap() = true;
    while driver.requests.try_recv().is_ok() {}
    let have = |request| match request {
        Request::Ask { have, .. } => have,
        other => panic!("{other:?} is no question"),
    };
    assert_eq!(have(agent.waking(&driver)).as_deref(), Some("1"));
    // SAFETY: kill takes two integers.
    unsafe { libc::kill(child, libc::SIGKILL) };
    let after = loop {
        match agent.waking(&driver) {
            Request::Ask { have: Some(_), .. } => {}
            other => break other,
        }
    };
    assert_eq!(
        after,
        Request::Failed {
            generation: Some("1".to_string()),
            text: "the child ended (signal: 9 (SIGKILL))".to_string(),
        }
    );
    assert_eq!(have(agent.waking(&driver)), None);
}

#[test]
fn a_question_that_fails_waits_for_the_next_request() {
    let driver = Driver::start(Holds::Wait);
    let agent = Agent::start(&driver, "supervisor", &[]);
    driver.hold(Holds::Generation(agent.manifest("1")));
    agent.wake();
    let child = agent.running("1");
    // SAFETY: kill takes two integers.
    unsafe { libc::kill(child, libc::SIGKILL) };
    until("the report comes", || {
        matches!(driver.next(), Request::Failed { .. })
    });

    // One request that no wakeup sent, and the driver refuses the question.
    driver.hold(Holds::NoStart);
    assert_eq!(agent.probe(), Some(503));
    assert_eq!(driver.next_have(), None);
    // The agent asks again each second when the question stays.
    assert!(
        driver
            .requests
            .recv_timeout(Duration::from_millis(2500))
            .is_err()
    );
    assert_eq!(agent.probe(), Some(503));
    assert_eq!(driver.next_have(), None);
}

// The agent reads the kernel's table of Linux.
#[cfg(target_os = "linux")]
#[test]
fn a_generation_runs_when_the_address_of_its_manifest_listens() {
    use std::net::{Ipv4Addr, SocketAddrV4};

    let driver = Driver::start(Holds::Wait);
    let agent = Agent::start(&driver, "supervisor", &[]);
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port());
    let mut manifest = agent.manifest("1");
    manifest.wait_listen = Some(address);
    driver.hold(Holds::Generation(manifest));
    agent.running("1");
    // The child runs and nothing listens: the agent does not say that it
    // has the generation.
    while let Ok(request) = driver.requests.recv_timeout(Duration::from_millis(500)) {
        assert!(!matches!(request, Request::Ask { have: Some(_), .. }));
    }
    assert_eq!(agent.probe(), Some(503));
    let _listener = TcpListener::bind(address).unwrap();
    until("the agent has generation 1", || {
        driver.next_have().as_deref() == Some("1")
    });
    agent.wake();

    // A child that ends before its address listens.
    let other = SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port());
    let mut manifest = agent.manifest("2");
    manifest.wait_listen = Some(other);
    manifest.argv = ["/bin/sh", "-c", "exit 3"].map(str::to_string).to_vec();
    driver.hold(Holds::Generation(manifest));
    assert_eq!(agent.probe(), Some(503));
    let failed = loop {
        if let failed @ Request::Failed { .. } = driver.next() {
            break failed;
        }
    };
    assert_eq!(
        failed,
        Request::Failed {
            generation: Some("2".to_string()),
            text: format!("the child ended (exit status: 3) before {other} listened"),
        }
    );
    assert_eq!(read(&agent.token()), None);
}

#[test]
fn the_key_of_the_container_stays_with_the_agent() {
    let driver = Driver::start(Holds::Wait);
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
    driver.hold(Holds::Generation(manifest));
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
    let driver = Driver::start(Holds::Wait);
    let agent = Agent::start(&driver, "supervisor", &[]);
    // The agent asks after its start.
    driver.next();
    let environ = format!("/proc/{}/environ", agent.process.id());
    let error = std::fs::read(&environ).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{environ}");
}

#[test]
fn an_agent_with_no_key_in_its_environment_does_not_start() {
    let driver = Driver::start(Holds::Wait);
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
    let driver = Driver::start(Holds::Wait);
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

#[test]
fn a_reply_for_another_container_opens_no_gate() {
    let driver = Driver::start(Holds::Wait);
    let agent = Agent::start(&driver, "supervisor", &[]);
    // The token of another actor was on the question, or the question was
    // in the box of the other container.
    for to in [("actor-2", Role::Supervisor), (ACTOR, Role::Sandbox)] {
        *driver.to.lock().unwrap() = to;
        driver.hold(Holds::Generation(agent.manifest("1")));
        while driver.requests.try_recv().is_ok() {}
        for _ in 0..2 {
            let question = agent.waking(&driver);
            assert!(matches!(question, Request::Ask { have: None, .. }));
        }
        assert_eq!(agent.probe(), Some(503));
        assert_eq!(agent.child("1"), None);
        assert_eq!(read(&agent.token()), None);
    }

    *driver.to.lock().unwrap() = (ACTOR, Role::Supervisor);
    agent.wake();
    agent.running("1");
}

#[test]
fn a_reply_from_the_holder_of_the_key_of_the_container_opens_no_gate() {
    let driver = Driver::start(Holds::Wait);
    let agent = Agent::start(&driver, "supervisor", &[]);
    *driver.forges.lock().unwrap() = true;
    driver.hold(Holds::Generation(agent.manifest("1")));
    while driver.requests.try_recv().is_ok() {}
    // Two more questions of the wakeup: the agent opened no reply.
    for _ in 0..2 {
        let question = agent.waking(&driver);
        assert!(matches!(question, Request::Ask { have: None, .. }));
    }
    assert_eq!(agent.probe(), Some(503));
    assert_eq!(agent.child("1"), None);
    assert_eq!(read(&agent.token()), None);

    *driver.forges.lock().unwrap() = false;
    agent.wake();
    agent.running("1");
}

#[test]
fn a_keep_of_a_generation_that_the_container_does_not_run_opens_no_gate() {
    let driver = Driver::start(Holds::Keep("1".to_string()));
    let agent = Agent::start(&driver, "supervisor", &[]);
    for _ in 0..2 {
        let question = agent.waking(&driver);
        assert!(matches!(question, Request::Ask { have: None, .. }));
    }

    // With a child of another generation.
    driver.hold(Holds::Generation(agent.manifest("1")));
    agent.wake();
    let child = agent.running("1");
    driver.hold(Holds::Keep("2".to_string()));
    while driver.requests.try_recv().is_ok() {}
    for _ in 0..2 {
        let question = agent.waking(&driver);
        assert!(matches!(question, Request::Ask { have: Some(_), .. }));
    }
    assert!(runs(child));
}

#[test]
fn a_reply_to_an_earlier_question_opens_no_gate() {
    let driver = Driver::start(Holds::Wait);
    let agent = Agent::start(&driver, "supervisor", &[]);
    driver.hold(Holds::Generation(agent.manifest("1")));
    agent.wake();
    agent.running("1");

    // The last box is the `keep` of that wakeup.
    *driver.repeats.lock().unwrap() = true;
    while driver.requests.try_recv().is_ok() {}
    for _ in 0..2 {
        let question = agent.waking(&driver);
        assert!(matches!(question, Request::Ask { have: Some(_), .. }));
    }

    *driver.repeats.lock().unwrap() = false;
    agent.wake();
}

#[test]
fn a_sandbox_container_that_does_not_start_as_root_reports_it() {
    // SAFETY: geteuid reads one value of the process.
    let euid = unsafe { libc::geteuid() };
    assert_ne!(euid, 0, "run the tests as another user than root");
    let driver = Driver::start(Holds::Wait);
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
            text: format!("the container starts as uid {euid}: the image must not name a USER"),
        }
    );
    assert_eq!(agent.probe(), Some(503));
    // It asks for nothing, and the phase changed nothing.
    assert!(
        driver
            .requests
            .recv_timeout(Duration::from_millis(500))
            .is_err()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
