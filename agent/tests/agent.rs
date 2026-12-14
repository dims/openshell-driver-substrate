// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The agent binary, as another user than root: it ends before its root
//! phase, or it reports that the phase did not run. The tests of
//! `src/run/tests.rs` have the boot after the phase.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use wire::{Request, SecretKey};

#[path = "support/probe.rs"]
mod probe;
#[path = "support/quiet.rs"]
mod quiet;

/// The uid of the agent's actor.
const ACTOR: &str = "actor-1";

const LIMIT: Duration = Duration::from_secs(30);

/// A driver that the test plays. It answers each request with 200.
struct Driver {
    port: u16,
    key: SecretKey,
    /// The key of the agent's container.
    agent: SecretKey,
    /// Where Substrate writes the uid of the agent's actor.
    actor: tempfile::NamedTempFile,
    /// Where Substrate writes the CA of its egress. The driver of the test
    /// has a certificate that signs itself.
    egress_ca: tempfile::NamedTempFile,
    requests: Receiver<Request>,
}

impl Driver {
    fn start() -> Self {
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
        let (seen, requests) = channel();
        let (own, container) = (key.clone(), agent.public());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let connection = ServerConnection::new(tls.clone()).unwrap();
                let mut stream = StreamOwned::new(connection, stream);
                // The agent of a test that ended sends no whole request.
                let Some(body) = read_body(&mut stream) else {
                    continue;
                };
                let (actor, request) = Request::open(&body, &container, &own)
                    .expect("a request is in a box from the key of the container");
                assert_eq!(actor, ACTOR, "a request names the actor of the agent");
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
                stream.flush().unwrap();
                // The test is over when nothing takes the request.
                let _ = seen.send(request.unwrap());
            }
        });
        Self {
            port,
            key,
            agent,
            actor,
            egress_ca,
            requests,
        }
    }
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

/// The agent binary as the template of `driver` starts it. The paths of its
/// root phase are in `dir`.
fn command(driver: &Driver, probe_port: u16, dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_openshell-substrate-agent"));
    command
        .args(["--endpoint", &format!("127.0.0.1:{}", driver.port)])
        .args(["--driver-key", &driver.key.public().to_string()])
        .arg("--actor-uid-file")
        .arg(driver.actor.path())
        .arg("--egress-ca-file")
        .arg(driver.egress_ca.path())
        .args(["--dns", "127.0.0.1:53"])
        .args(["--probe-port", &probe_port.to_string()])
        .args(["--uid", "1000", "--gid", "1000"])
        .arg("--resolver-file")
        .arg(dir.join("resolv.conf"))
        .args(["--nameserver", "127.0.0.53"])
        .arg("--private-dir")
        .arg(dir.join("private"))
        .arg("--public-dir")
        .arg(dir.join("public"))
        .arg("--workdir")
        .arg(dir.join("sandbox"))
        .env(wire::KEY_ENV, driver.agent.hex());
    command
}

/// An agent that runs. It ends with the test.
struct Agent(Child);

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn an_agent_with_no_key_in_its_environment_does_not_start() {
    let driver = Driver::start();
    let dir = tempfile::tempdir().unwrap();
    for key in [None, Some("not a key")] {
        let mut command = command(&driver, 0, dir.path());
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
    let driver = Driver::start();
    let dir = tempfile::tempdir().unwrap();
    let file = driver.actor.path();
    for text in [Some(""), Some("\n"), None] {
        match text {
            Some(text) => std::fs::write(file, text).unwrap(),
            None => std::fs::remove_file(file).unwrap(),
        }
        let output = command(&driver, 0, dir.path()).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{text:?}");
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(
            said.starts_with(&format!("agent: {}", file.display())),
            "{said}"
        );
    }
}

#[test]
fn a_sandbox_container_that_does_not_start_as_root_reports_it() {
    // SAFETY: geteuid reads one value of the process.
    let euid = unsafe { libc::geteuid() };
    assert_ne!(euid, 0, "run the tests as another user than root");
    let driver = Driver::start();
    let dir = tempfile::tempdir().unwrap();
    let probe_port = free_port();
    let _agent = Agent(command(&driver, probe_port, dir.path()).spawn().unwrap());
    assert_eq!(
        driver.requests.recv_timeout(LIMIT).unwrap(),
        Request::Failed {
            generation: None,
            text: format!(
                "the container starts as uid {euid}: Substrate did not apply the template's run_as_user"
            ),
            code: None,
        }
    );
    // The driver has the report: the wakeup can end.
    let begin = Instant::now();
    while probe::status(probe_port) != Some(200) {
        assert!(begin.elapsed() < LIMIT, "the probe gets 200");
        std::thread::sleep(Duration::from_millis(20));
    }
    // It asks for nothing, and the phase changed nothing.
    quiet::quiet(&driver.requests, LIMIT, |request| panic!("{request:?}")).unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
