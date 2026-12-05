// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The endpoint of the agents. An agent POSTs a `wire::Request` in a box
//! from the key of its container, and Substrate's egress puts the actor's
//! token on it. The token says which actor sends the request, and the key
//! says which container of it. The key is the same in each actor, so the box
//! names the actor too. The answer to a question is in a box to the key of
//! the question, and that box names the actor and the container.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use wire::{Reply, Request, Role, SecretKey};

use crate::jwt::ActorJwtVerifier;
use crate::keys;
use crate::registry::Registry;
use crate::tickets::{Answer, Tickets};

/// The driver keeps this many characters of a report.
const TEXT_LIMIT: usize = 1024;
/// The driver reads this many bytes of a request. A message is much shorter.
const BODY_LIMIT: usize = 64 * 1024;

pub struct Endpoint {
    pub atespace: String,
    pub verifier: ActorJwtVerifier,
    pub registry: Arc<Registry>,
    pub tickets: Arc<Tickets>,
    /// Each agent has the public half: it seals each request to it and
    /// takes a reply from it only. The key of each container's agent is
    /// made from it.
    pub key: SecretKey,
}

pub fn router(endpoint: Arc<Endpoint>) -> Router {
    Router::new()
        .route(wire::PATH, post(agent))
        .with_state(endpoint)
}

pub(crate) type Refusal = (StatusCode, &'static str);

const NO_SANDBOX: Refusal = (
    StatusCode::NOT_FOUND,
    "the driver has no sandbox for the actor",
);

const OTHER_ACTOR: Refusal = (
    StatusCode::FORBIDDEN,
    "the token is of another actor of the name",
);

async fn agent(State(endpoint): State<Arc<Endpoint>>, headers: HeaderMap, body: Body) -> Response {
    match endpoint.answer(&headers, body).await {
        Ok(body) => body.into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

impl Endpoint {
    /// The body of the 200: the sealed reply to a question, and nothing to
    /// a report.
    async fn answer(&self, headers: &HeaderMap, body: Body) -> Result<Vec<u8>, Refusal> {
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or((StatusCode::UNAUTHORIZED, "the request has no bearer token"))?;
        let (actor, uid) = self.verifier.verify(token).await.map_err(|err| {
            // The text has parts of the token: no line of its own in the log.
            tracing::warn!(?err, "agent request with a token that is refused");
            (StatusCode::UNAUTHORIZED, "the token is refused")
        })?;
        let name = actor
            .strip_prefix(&self.atespace)
            .and_then(|name| name.strip_prefix('/'))
            .ok_or((StatusCode::FORBIDDEN, "the actor is in another atespace"))?;
        if self.registry.generation(name).is_none() {
            return Err(NO_SANDBOX);
        }
        // Only now: the driver reads nothing from another sender.
        let body = axum::body::to_bytes(body, BODY_LIMIT);
        let body = tokio::time::timeout(Duration::from_secs(10), body)
            .await
            .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "the request did not come"))?
            .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "the request is too long"))?;
        // The token says which actor asks, not which process of it. Only
        // an agent has the key of its container.
        let opened = [Role::Supervisor, Role::Sandbox]
            .into_iter()
            .find_map(|role| {
                let container = keys::agent(&self.key, role).public();
                Request::open(&body, &container, &self.key).map(|request| (role, request))
            });
        let Some((role, (from, request))) = opened else {
            tracing::warn!(actor = name, "request in no box of an agent");
            return Err((
                StatusCode::FORBIDDEN,
                "the request is in no box of an agent of this driver",
            ));
        };
        // The box of an agent of another actor, with this token on it.
        if from != uid {
            tracing::warn!(actor = name, "request of an agent of another actor");
            return Err((
                StatusCode::FORBIDDEN,
                "the request is of an agent of another actor",
            ));
        }
        match request {
            Ok(Request::Ask { have, key }) => {
                let (actor, have) = ((name, uid.as_str()), have.as_deref());
                let reply = reply(&self.registry, &self.tickets, actor, role, have)?;
                if let Reply::Run(manifest) = &reply {
                    tracing::info!(
                        actor = name,
                        role = role.name(),
                        generation = manifest.generation,
                        "part of a launch handed out"
                    );
                }
                Ok(reply.seal(&uid, role, &key, &self.key))
            }
            Ok(Request::Failed { generation, text }) => {
                let text = format!("the {} container: {text}", role.name());
                self.report(name, &uid, generation.as_deref(), &text)
                    .then(Vec::new)
                    .ok_or(OTHER_ACTOR)
            }
            // An agent of another version says so here, and the driver
            // shows it as the reason that the start fails.
            Err(err) => {
                self.report(name, &uid, None, &format!("the agent's request: {err}"));
                Err((
                    StatusCode::BAD_REQUEST,
                    "the request is no message of this version",
                ))
            }
        }
    }

    fn report(&self, name: &str, uid: &str, about: Option<&str>, text: &str) -> bool {
        let text: String = text.chars().take(TEXT_LIMIT).collect();
        tracing::warn!(actor = name, text, "a container has no child");
        self.tickets.report(name, uid, about, text)
    }
}

/// The reply to the agent of `role` in the actor `(name, uid)`, which says
/// that it runs generation `have`.
pub(crate) fn reply(
    registry: &Registry,
    tickets: &Tickets,
    (name, uid): (&str, &str),
    role: Role,
    have: Option<&str>,
) -> Result<Reply, Refusal> {
    let kept = registry.generation(name).ok_or(NO_SANDBOX)?;
    match (tickets.ask(name, uid, role, have), have) {
        // Both agents said that they run the launch of the start. The
        // registry takes it here: the call of the start can end before it
        // returns.
        (Answer::Reply(Reply::Keep(taken)), _) if role == Role::Sandbox && taken != kept => {
            registry.set_generation(name, &taken).map_err(|err| {
                tracing::error!(actor = name, %err, "the registry did not take the launch");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the driver cannot write its registry",
                )
            })?;
            Ok(Reply::Keep(taken))
        }
        (Answer::Reply(reply), _) => Ok(reply),
        (Answer::Again(manifest), _) => {
            tracing::warn!(
                actor = name,
                role = role.name(),
                generation = manifest.generation,
                "part of a launch handed out again"
            );
            Ok(Reply::Run(manifest))
        }
        // A wakeup that is no start of the driver: the container keeps the
        // launch of the last start.
        (Answer::NoTicket, Some(have)) if have == kept => Ok(Reply::Keep(kept)),
        (Answer::NoTicket, _) => Err((StatusCode::NOT_FOUND, "no start of the actor is under way")),
        (Answer::OtherActor, _) => Err(OTHER_ACTOR),
        (Answer::Refused(why), _) => {
            tracing::warn!(actor = name, role = role.name(), why, "agent refused");
            Err((StatusCode::CONFLICT, why))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command};
    use std::sync::Mutex;
    use std::time::Instant;

    use axum::body::Bytes;
    use axum::http::{HeaderValue, Request as HttpRequest};
    use serde_json::json;
    use tower::ServiceExt;
    use tower::util::MapRequestLayer;
    use wire::Manifest;

    use super::*;
    use crate::config::tests::example;
    use crate::jwt::tests::{Idp, claims, with};
    use crate::plan::Launch;
    use crate::tickets::tests::{launch, manifest};
    use crate::{layout, shape};

    /// The key in the environment of the container of `role`, in a template
    /// of the driver with the key `driver`.
    fn container_key(driver: &SecretKey, role: Role) -> SecretKey {
        let config = example();
        let template = shape::template(&config, driver, "image@sha256:i", config.size.default);
        let container = template.containers.iter().find(|c| c.name == role.name());
        let [variable] = container.unwrap().env.as_slice() else {
            panic!("the environment has the key only");
        };
        assert_eq!(variable.name, wire::KEY_ENV);
        variable.value.parse().unwrap()
    }

    /// The endpoint of atespace `ws` with the sandbox `alice`. The token of
    /// `claims()` is the one of actor `ws/alice`, uid `u1`.
    struct Fixture {
        app: Router,
        registry: Arc<Registry>,
        tickets: Arc<Tickets>,
        /// The driver's key.
        key: SecretKey,
        idp: Idp,
        _dir: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        let idp = Idp::start().await;
        let dir = tempfile::tempdir().unwrap();
        let registry = Arc::new(Registry::open(dir.path().to_path_buf()).unwrap());
        registry.put("alice", "name-of-alice").unwrap();
        let tickets = Arc::new(Tickets::default());
        let key = SecretKey::generate();
        Fixture {
            key: key.clone(),
            app: router(Arc::new(Endpoint {
                atespace: "ws".to_string(),
                verifier: idp.verifier(),
                registry: registry.clone(),
                tickets: tickets.clone(),
                key,
            })),
            registry,
            tickets,
            idp,
            _dir: dir,
        }
    }

    impl Fixture {
        async fn post(&self, token: Option<&str>, body: Vec<u8>) -> (StatusCode, Vec<u8>) {
            self.send(token, Body::from(body)).await
        }

        async fn send(&self, token: Option<&str>, body: Body) -> (StatusCode, Vec<u8>) {
            let mut request = HttpRequest::post(wire::PATH);
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            let response = self
                .app
                .clone()
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, body.to_vec())
        }

        /// `request` in the box of the agent of `role` in actor `ws/alice`.
        fn sealed(&self, role: Role, request: &Request) -> Vec<u8> {
            request.seal("u1", &self.key.public(), &container_key(&self.key, role))
        }

        /// The question of the agent of `role`, as actor `ws/alice`, and the
        /// reply that the agent of that container opens with the key of the
        /// question.
        async fn ask(&self, role: Role, have: Option<&str>) -> Result<Reply, (StatusCode, String)> {
            let question = SecretKey::generate();
            let request = Request::Ask {
                have: have.map(str::to_string),
                key: question.public(),
            };
            let token = self.idp.token(&claims());
            match self.post(Some(&token), self.sealed(role, &request)).await {
                (StatusCode::OK, body) => {
                    Ok(Reply::open(&body, &self.key.public(), &question, "u1", role).unwrap())
                }
                (status, body) => Err((status, String::from_utf8(body).unwrap())),
            }
        }

        async fn report(&self, text: &str) -> StatusCode {
            let request = Request::Failed {
                generation: None,
                text: text.to_string(),
            };
            let token = self.idp.token(&claims());
            let sealed = self.sealed(Role::Sandbox, &request);
            self.post(Some(&token), sealed).await.0
        }
    }

    #[tokio::test]
    async fn only_the_token_of_a_sandbox_of_the_driver_gets_an_answer() {
        let fixture = fixture().await;
        let _start = fixture.tickets.put("alice", "u1", launch("g1"));
        let question = Request::Ask {
            have: None,
            key: SecretKey::generate().public(),
        };
        let report = Request::Failed {
            generation: None,
            text: "no child".to_string(),
        };
        let token = |claims| Some(fixture.idp.token(&claims));
        for (token, status) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some("not.a.token".to_string()), StatusCode::UNAUTHORIZED),
            (
                token(with("sub", json!("actor/other/alice"))),
                StatusCode::FORBIDDEN,
            ),
            // Atespace `ws2` has the name of `ws` as its first part.
            (
                token(with("sub", json!("actor/ws2/alice"))),
                StatusCode::FORBIDDEN,
            ),
            (
                token(with("sub", json!("actor/ws/bob"))),
                StatusCode::NOT_FOUND,
            ),
            (
                token(with("actor.ate.dev", json!({"actorUID": "u2"}))),
                StatusCode::FORBIDDEN,
            ),
        ] {
            for request in [&question, &report] {
                let sealed = fixture.sealed(Role::Supervisor, request);
                let (answer, _) = fixture.post(token.as_deref(), sealed).await;
                assert_eq!(answer, status, "{token:?} {request:?}");
            }
        }
        // None of them made a report.
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert_eq!(
            fixture.ask(Role::Supervisor, None).await,
            Ok(Reply::Run(manifest("g1", "supervisor")))
        );
    }

    #[tokio::test]
    async fn a_request_in_no_box_of_an_agent_gets_nothing_and_changes_nothing() {
        let fixture = fixture().await;
        let _start = fixture.tickets.put("alice", "u1", launch("g2"));
        let token = fixture.idp.token(&claims());
        let question = Request::Ask {
            have: Some("g2".to_string()),
            key: SecretKey::generate().public(),
        };
        let report = Request::Failed {
            generation: Some("g2".to_string()),
            text: "no child".to_string(),
        };

        // Another process of the actor: the egress puts the token of the
        // actor on its request too, and it has no key of a container.
        let (driver, other) = (fixture.key.public(), SecretKey::generate());
        let supervisor = container_key(&fixture.key, Role::Supervisor);
        for request in [&question, &report] {
            for body in [
                br#"{"version":6,"actor":"u1","body":{"failed":{"generation":"g2","text":"no child"}}}"#
                    .to_vec(),
                request.seal("u1", &driver, &other),
                // The box of an agent of another driver.
                request.seal("u1", &other.public(), &supervisor),
                Vec::new(),
            ] {
                let (status, said) = fixture.post(Some(&token), body).await;
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert_eq!(
                    String::from_utf8(said).unwrap(),
                    "the request is in no box of an agent of this driver"
                );
            }
        }
        // None of them is a report, and none said that the supervisor
        // container runs the launch.
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert_eq!(fixture.ask(Role::Sandbox, None).await, Ok(Reply::Wait));
    }

    #[tokio::test]
    async fn a_request_of_an_agent_of_another_actor_gets_nothing_and_changes_nothing() {
        let fixture = fixture().await;
        let _start = fixture.tickets.put("alice", "u1", launch("g2"));
        let token = fixture.idp.token(&claims());
        let question = Request::Ask {
            have: Some("g2".to_string()),
            key: SecretKey::generate().public(),
        };
        let report = Request::Failed {
            generation: None,
            text: "no child".to_string(),
        };

        // The keys of the containers are the same in each actor. Somebody
        // sends the request of an agent of actor `u2` again, with the token
        // of this one.
        let supervisor = container_key(&fixture.key, Role::Supervisor);
        let driver = fixture.key.public();
        for sealed in [
            question.seal("u2", &driver, &supervisor),
            report.seal("u2", &driver, &supervisor),
            // A box of that agent that holds no request of this version.
            Reply::Wait.seal("u2", Role::Supervisor, &driver, &supervisor),
        ] {
            let (status, said) = fixture.post(Some(&token), sealed).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(
                String::from_utf8(said).unwrap(),
                "the request is of an agent of another actor"
            );
        }
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert_eq!(fixture.ask(Role::Sandbox, None).await, Ok(Reply::Wait));
    }

    #[tokio::test]
    async fn a_question_gets_the_part_of_its_container_in_a_box_for_its_key() {
        let fixture = fixture().await;
        let _start = fixture.tickets.put("alice", "u1", launch("g2"));

        let question = SecretKey::generate();
        let request = Request::Ask {
            have: None,
            key: question.public(),
        };
        let token = fixture.idp.token(&claims());
        let sealed = fixture.sealed(Role::Supervisor, &request);
        let (status, sealed) = fixture.post(Some(&token), sealed).await;
        assert_eq!(status, StatusCode::OK);
        // A reader of the template and of the hop has the keys of the
        // containers and not the key of the question.
        let driver = fixture.key.public();
        for other in [
            SecretKey::generate(),
            container_key(&fixture.key, Role::Supervisor),
            container_key(&fixture.key, Role::Sandbox),
        ] {
            assert!(Reply::open(&sealed, &driver, &other, "u1", Role::Supervisor).is_err());
        }
        // The box names the actor of the token and the container of the key
        // that the question came in.
        let open = |actor, role| Reply::open(&sealed, &driver, &question, actor, role);
        for (actor, role) in [("u2", Role::Supervisor), ("u1", Role::Sandbox)] {
            assert_eq!(
                open(actor, role).unwrap_err(),
                "the reply is for the supervisor container of actor u1"
            );
        }
        assert_eq!(
            open("u1", Role::Supervisor),
            Ok(Reply::Run(manifest("g2", "supervisor")))
        );

        // The key of the box says which container asks. The start goes on.
        assert_eq!(
            fixture.ask(Role::Sandbox, Some("g1")).await,
            Ok(Reply::Wait)
        );
        assert_eq!(
            fixture.ask(Role::Supervisor, Some("g1")).await,
            Ok(Reply::Run(manifest("g2", "supervisor")))
        );
        assert_eq!(
            fixture.ask(Role::Supervisor, Some("g2")).await,
            Ok(Reply::Keep("g2".to_string()))
        );
        assert_eq!(
            fixture.ask(Role::Sandbox, None).await,
            Ok(Reply::Run(manifest("g2", "sandbox")))
        );
    }

    #[tokio::test]
    async fn a_wakeup_with_no_start_keeps_the_launch_of_the_last_start() {
        let fixture = fixture().await;
        fixture.registry.set_generation("alice", "g2").unwrap();
        assert_eq!(
            fixture.ask(Role::Sandbox, Some("g2")).await,
            Ok(Reply::Keep("g2".to_string()))
        );
        let no_start = Err((
            StatusCode::NOT_FOUND,
            "no start of the actor is under way".to_string(),
        ));
        assert_eq!(fixture.ask(Role::Sandbox, Some("g1")).await, no_start);
        assert_eq!(fixture.ask(Role::Sandbox, None).await, no_start);
    }

    #[tokio::test]
    async fn the_registry_takes_the_launch_that_both_agents_run() {
        let fixture = fixture().await;
        fixture.registry.set_generation("alice", "g1").unwrap();
        let start = fixture.tickets.put("alice", "u1", launch("g2"));
        let kept = || fixture.registry.generation("alice").unwrap();

        for have in [Some("g1"), Some("g2")] {
            let _ = fixture.ask(Role::Supervisor, have).await;
        }
        assert_eq!(
            fixture.ask(Role::Sandbox, Some("g1")).await,
            Ok(Reply::Run(manifest("g2", "sandbox")))
        );
        assert_eq!(kept(), "g1");

        // The registry cannot write: the agent does not open its gate.
        let entries = fixture._dir.path();
        let away = entries.with_extension("away");
        std::fs::rename(entries, &away).unwrap();
        assert_eq!(
            fixture.ask(Role::Sandbox, Some("g2")).await,
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "the driver cannot write its registry".to_string()
            ))
        );
        std::fs::rename(&away, entries).unwrap();
        assert_eq!(
            fixture.ask(Role::Sandbox, Some("g2")).await,
            Ok(Reply::Keep("g2".to_string()))
        );
        assert_eq!(kept(), "g2");

        // The call of the start ended, or the gateway dropped it.
        drop(start);
        for role in [Role::Supervisor, Role::Sandbox] {
            assert_eq!(
                fixture.ask(role, Some("g2")).await,
                Ok(Reply::Keep("g2".to_string()))
            );
        }
    }

    #[tokio::test]
    async fn a_report_is_why_the_container_has_no_child() {
        let fixture = fixture().await;
        let failed = || fixture.tickets.failed("alice", "u1");
        assert_eq!(fixture.report("the child ended").await, StatusCode::OK);
        assert_eq!(failed().unwrap(), "the sandbox container: the child ended");

        fixture.tickets.forget("alice");
        assert_eq!(fixture.report(&"x".repeat(2000)).await, StatusCode::OK);
        assert_eq!(failed().unwrap().chars().count(), TEXT_LIMIT);

        // A box of an agent that holds no request of this version: here
        // a reply.
        fixture.tickets.forget("alice");
        let token = fixture.idp.token(&claims());
        let sandbox = container_key(&fixture.key, Role::Sandbox);
        let no_request = Reply::Wait.seal("u1", Role::Sandbox, &fixture.key.public(), &sandbox);
        assert_eq!(
            fixture.post(Some(&token), no_request).await.0,
            StatusCode::BAD_REQUEST
        );
        assert!(
            failed().unwrap().starts_with("the agent's request: "),
            "{:?}",
            failed()
        );
    }

    /// A body that never comes.
    fn no_body() -> Body {
        Body::from_stream(tokio_stream::pending::<std::io::Result<Bytes>>())
    }

    #[tokio::test]
    async fn the_driver_reads_a_short_request_of_its_sandbox_only() {
        let fixture = fixture().await;
        let token = fixture.idp.token(&claims());
        for (token, status) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some("not.a.token".to_string()), StatusCode::UNAUTHORIZED),
            (
                Some(fixture.idp.token(&with("sub", json!("actor/ws/bob")))),
                StatusCode::NOT_FOUND,
            ),
        ] {
            let answer = fixture.send(token.as_deref(), no_body());
            let (answer, _) = tokio::time::timeout(Duration::from_secs(5), answer)
                .await
                .expect("the driver waits for no body");
            assert_eq!(answer, status, "{token:?}");
        }

        let long = vec![b' '; BODY_LIMIT + 1];
        assert_eq!(
            fixture.post(Some(&token), long).await.0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        // The keys of the IdP are there: the clock stops for the wait.
        tokio::time::pause();
        let answer = fixture.send(Some(&token), no_body());
        let (answer, _) = tokio::time::timeout(Duration::from_secs(60), answer)
            .await
            .expect("the wait for a body has an end");
        assert_eq!(answer, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_refused_token_writes_one_line_of_the_log() {
        let fixture = fixture().await;
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        // With two subscribers in the process, tracing asks each of them
        // about a log line, and not only the one of the thread that is first.
        let _other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _guard = tracing::subscriber::set_default(subscriber);

        let token = fixture
            .idp
            .token_of_key("k2\nWARN a line of the sender", &claims());
        let (status, _) = fixture.post(Some(&token), Vec::new()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("a line of the sender"), "{log}");
        assert_eq!(log.lines().count(), 1, "{log}");
    }

    /// The agent binary of `agent/` in the supervisor role, in a process
    /// group of its own with each child that it starts.
    struct Agent {
        process: Child,
        probe_port: u16,
    }

    impl Agent {
        /// `actor_uid` is the file where Substrate writes the uid of the
        /// actor.
        fn start(endpoint: u16, driver: &SecretKey, actor_uid: &Path) -> Self {
            let target = concat!(env!("CARGO_MANIFEST_DIR"), "/agent/target");
            let built = Command::new(env!("CARGO"))
                .args(["build", "--quiet", "--manifest-path"])
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/agent/Cargo.toml"))
                .args(["--target-dir", target])
                .status()
                .unwrap();
            assert!(built.success(), "the agent builds");
            // The agent listens on each address, and macOS refuses that for
            // a port that a socket of another user has.
            let probe_port = loop {
                let port = TcpListener::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap()
                    .port();
                match TcpListener::bind(("0.0.0.0", port)) {
                    Ok(_) => break port,
                    Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
                    Err(e) => panic!("a listener on port {port} of each address: {e}"),
                }
            };
            let process = Command::new(format!("{target}/debug/openshell-substrate-agent"))
                .arg(Role::Supervisor.name())
                .args(["--endpoint", &format!("127.0.0.1:{endpoint}")])
                .args(["--driver-key", &driver.public().to_string()])
                .arg("--actor-uid-file")
                .arg(actor_uid)
                .args(["--dns", "127.0.0.1:53"])
                .args(["--probe-port", &probe_port.to_string()])
                .env(wire::KEY_ENV, container_key(driver, Role::Supervisor).hex())
                .process_group(0)
                .spawn()
                .unwrap();
            Self {
                process,
                probe_port,
            }
        }

        /// One request of the wakeup probe: the status, or nothing while
        /// the agent does not listen yet.
        fn probe(&self) -> Option<u16> {
            let mut stream = TcpStream::connect(("127.0.0.1", self.probe_port)).ok()?;
            let request = format!("GET {} HTTP/1.1\r\nHost: probe\r\n\r\n", layout::PROBE_PATH);
            stream.write_all(request.as_bytes()).ok()?;
            let mut answer = String::new();
            stream.read_to_string(&mut answer).ok()?;
            answer.split(' ').nth(1)?.parse().ok()
        }

        /// Ask as Substrate does at a wakeup: until the first 200.
        fn wake(&self) {
            until("the probe gets 200", || self.probe() == Some(200));
        }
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

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let begin = Instant::now();
        while !done() {
            assert!(begin.elapsed() < Duration::from_secs(30), "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn runs(pid: i32) -> bool {
        // SAFETY: kill with signal 0 only asks if the process is there.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// The two halves of a start, each of them the real one. A layer puts
    /// the token of the actor on each request, as Substrate's egress does.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_agent_binary_runs_what_the_endpoint_hands_out() {
        let fixture = fixture().await;
        let token = format!("Bearer {}", fixture.idp.token(&claims()));
        let token = HeaderValue::try_from(token).unwrap();
        let egress = MapRequestLayer::new(move |mut request: HttpRequest<Body>| {
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, token.clone());
            request
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = fixture.app.clone().layer(egress);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // The supervisor of a generation writes its process id.
        let dir = tempfile::tempdir().unwrap();
        let file = |generation: &str| dir.path().join(generation);
        let start = |generation: &str| {
            let supervisor = Manifest {
                argv: ["/bin/sh", "-c", r#"echo $$ > "$0"; exec sleep 600"#]
                    .map(str::to_string)
                    .into_iter()
                    .chain([file(generation).to_str().unwrap().to_string()])
                    .collect(),
                ..manifest(generation, "")
            };
            fixture
                .registry
                .set_generation("alice", generation)
                .unwrap();
            let launch = Launch {
                supervisor,
                ..launch(generation)
            };
            fixture.tickets.put("alice", "u1", launch)
        };
        let child = |generation: &str| -> i32 {
            let written = || {
                std::fs::read_to_string(file(generation))
                    .ok()
                    .filter(|pid| pid.ends_with('\n'))
            };
            until("the child writes its process id", || written().is_some());
            written().unwrap().trim_end().parse().unwrap()
        };

        // No start is under way: the gate stays shut.
        let actor_uid = dir.path().join("actor-uid");
        std::fs::write(&actor_uid, "u1").unwrap();
        let agent = Agent::start(port, &fixture.key, &actor_uid);
        until("the agent listens", || agent.probe().is_some());
        assert_eq!(agent.probe(), Some(503));

        let first_start = start("g1");
        agent.wake();
        let first = child("g1");
        assert!(runs(first));

        // A wakeup that is no start of the driver: the child stays.
        drop(first_start);
        agent.wake();
        assert!(runs(first));

        // The next start: a new child.
        let _second_start = start("g2");
        agent.wake();
        let second = child("g2");
        assert!(!runs(first));

        // The child ends: the driver has the report of the agent.
        // SAFETY: kill takes two integers.
        unsafe { libc::kill(second, libc::SIGKILL) };
        until("the agent reports the child", || {
            fixture.tickets.failed("alice", "u1").is_some()
        });
        assert_eq!(
            fixture.tickets.failed("alice", "u1").unwrap(),
            "the supervisor container: the child ended (signal: 9 (SIGKILL))"
        );
    }
}
