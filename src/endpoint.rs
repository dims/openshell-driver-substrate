// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The endpoint of the agents, over TLS only. An agent POSTs a
//! `wire::Request` in a box from the key of its container. Substrate's egress
//! ends the agent's TLS, puts the actor's token on the request and sends it
//! over TLS to the driver, whose certificate it verifies. The token says
//! which actor sends the request, and the key says which container of it.
//! The key is the same in each actor, so the box names the actor too. The
//! answer to a question is in a box to the key of the question, and that box
//! names the actor and the container.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use openshell_core::driver_utils::{
    SUPERVISOR_EXIT_WORKSPACE_VALIDATION_FAILED, WORKSPACE_VALIDATION_FAILED_MESSAGE,
};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::client::verify_server_name;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::server::ParsedCertificate;
use tokio_rustls::server::TlsStream;
use wire::{Manifest, Request, Role, SecretKey};

use crate::jwt::{self, ActorJwtVerifier};
use crate::registry::Registry;
use crate::tickets::{Answer, Reported, Tickets};
use crate::watch::{Notices, TEXT_LIMIT};
use crate::{keys, plan};

/// A question of the supervisor's agent waits this long for the one of the
/// sandbox container's agent, which says where the workload starts. The
/// agent asks again after a 503.
const HOLD: Duration = Duration::from_secs(2);

/// The reason of the platform event for a report.
const NO_CHILD: &str = "NoChild";
/// The driver reads this many bytes of a request. A message is much shorter.
const BODY_LIMIT: usize = 64 * 1024;
/// A connection has this long for its TLS handshake.
const HANDSHAKE: Duration = Duration::from_secs(10);

pub struct Endpoint {
    pub atespace: String,
    pub verifier: ActorJwtVerifier,
    pub registry: Arc<Registry>,
    pub tickets: Arc<Tickets>,
    /// The watch loops get the first report of a start as a platform event.
    pub notices: Notices,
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

/// The TLS of the endpoint, from a certificate chain and the key of its
/// first certificate, both in PEM. That certificate names `host`: Substrate's
/// egress verifies the name that the agents ask for.
pub fn tls(chain: &[u8], key: &[u8], host: &str) -> Result<Arc<ServerConfig>, String> {
    let chain = CertificateDer::pem_slice_iter(chain)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("the certificate chain: {e}"))?;
    let leaf = chain.first().ok_or("the certificate chain is empty")?;
    let leaf = ParsedCertificate::try_from(leaf).map_err(|e| format!("the certificate: {e}"))?;
    let name = ServerName::try_from(host).map_err(|e| format!("the name {host}: {e}"))?;
    verify_server_name(&leaf, &name)
        .map_err(|e| format!("the certificate does not name {host}: {e}"))?;
    let key = PrivateKeyDer::from_pem_slice(key).map_err(|e| format!("the key: {e}"))?;
    // The graph has two crypto providers of rustls, so the default builder
    // has none.
    let mut config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| format!("the certificate and the key: {e}"))?;
    // `axum::serve` speaks HTTP/1 here.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// A listener of `axum::serve` that hands out a connection after its TLS
/// handshake.
pub struct Listener {
    local: SocketAddr,
    accepted: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
}

impl Listener {
    pub fn new(
        mut listener: tokio::net::TcpListener,
        tls: Arc<ServerConfig>,
    ) -> std::io::Result<Self> {
        let local = listener.local_addr()?;
        let acceptor = TlsAcceptor::from(tls);
        let (sender, accepted) = mpsc::channel(1);
        tokio::spawn(async move {
            loop {
                let (stream, peer) = axum::serve::Listener::accept(&mut listener).await;
                let (acceptor, sender) = (acceptor.clone(), sender.clone());
                // A task for each handshake: a peer that sends nothing holds
                // no other one.
                tokio::spawn(async move {
                    match tokio::time::timeout(HANDSHAKE, acceptor.accept(stream)).await {
                        Ok(Ok(stream)) => {
                            let _ = sender.send((stream, peer)).await;
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(%peer, %err, "connection with no TLS handshake");
                        }
                        Err(_) => {
                            tracing::warn!(%peer, "connection whose TLS handshake did not end")
                        }
                    }
                });
            }
        });
        Ok(Self { local, accepted })
    }
}

impl axum::serve::Listener for Listener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let accepted = self.accepted.recv().await;
        accepted.expect("the accept task runs as long as the process")
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.local)
    }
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

const NOT_YET: Refusal = (
    StatusCode::SERVICE_UNAVAILABLE,
    "the agent of the sandbox container did not ask yet",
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
        let (actor, uid) = self.verifier.verify(token).await.map_err(|err| match err {
            jwt::Error::Token(err) => {
                // The text has parts of the token: no line of its own in
                // the log.
                tracing::warn!(?err, "agent request with a token that is refused");
                (StatusCode::UNAUTHORIZED, "the token is refused")
            }
            jwt::Error::Keys(err) => {
                tracing::warn!(?err, "agent request that the driver has no keys for");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the driver has no keys of the IdP",
                )
            }
        })?;
        let name = actor
            .strip_prefix(&self.atespace)
            .and_then(|name| name.strip_prefix('/'))
            .ok_or((StatusCode::FORBIDDEN, "the actor is in another atespace"))?;
        if !self.registry.holds(name) {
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
            // No launch has a relay, so the driver has no use for the key
            // of the agent's TLS client.
            Ok(Request::Ask {
                key,
                workdir,
                tls_spki: _,
            }) => {
                let workdir = workdir
                    .as_deref()
                    .filter(|_| role == Role::Sandbox)
                    .map(|dir| self.workspace(name, dir))
                    .transpose();
                let workdir = workdir.map_err(|why| {
                    let text = format!("the {} container: {why}", role.name());
                    self.report(name, &uid, None, &text);
                    (
                        StatusCode::CONFLICT,
                        "the working directory of the container is no workspace",
                    )
                })?;
                let until = tokio::time::Instant::now() + HOLD;
                let part = loop {
                    let changed = self.tickets.changed();
                    let part = part(&self.tickets, (name, &uid), role, workdir.as_deref());
                    if part != Err(NOT_YET)
                        || tokio::time::timeout_at(until, changed).await.is_err()
                    {
                        break part?;
                    }
                };
                Ok(part.seal(&uid, role, &key, &self.key))
            }
            Ok(Request::Failed {
                generation,
                text,
                code,
            }) => {
                let text = match (role, code) {
                    // The supervisor refused the working directory of the
                    // workload: OpenShell's text for it, as in its drivers.
                    (Role::Supervisor, Some(SUPERVISOR_EXIT_WORKSPACE_VALIDATION_FAILED)) => {
                        WORKSPACE_VALIDATION_FAILED_MESSAGE.to_string()
                    }
                    _ => format!("the {} container: {text}", role.name()),
                };
                let reported = self.report(name, &uid, generation.as_deref(), &text);
                if reported == Reported::OtherActor {
                    return Err(OTHER_ACTOR);
                }
                Ok(Vec::new())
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

    /// The workspace of the sandbox `name`, whose container starts in `dir`.
    /// Each start has the workspace of the first one: the workload can put
    /// a link in the place of its working directory, and the next start
    /// would take the directory behind the link.
    fn workspace(&self, name: &str, dir: &str) -> Result<String, String> {
        let root = plan::workspace_root(dir)?;
        match self.registry.keep_workdir(name, &root) {
            Ok(true) => Ok(root),
            Ok(false) => Err(format!(
                "the working directory '{root}' is not the one of the first start"
            )),
            Err(err) => Err(format!(
                "the driver did not keep the working directory: {err}"
            )),
        }
    }

    fn report(&self, name: &str, uid: &str, about: Option<&str>, text: &str) -> Reported {
        let text: String = text.chars().take(TEXT_LIMIT).collect();
        tracing::warn!(actor = name, text, "a container has no child");
        let reported = self.tickets.report(name, uid, about, text.clone());
        if reported == Reported::First {
            self.notices.event(name, "Warning", NO_CHILD, text);
        }
        reported
    }
}

/// The part of the launch for the agent of `role` in the actor
/// `(name, uid)`. The one of the sandbox container says that the workload
/// starts in `workdir`. A boot that no start of the driver made gets none.
pub(crate) fn part(
    tickets: &Tickets,
    (name, uid): (&str, &str),
    role: Role,
    workdir: Option<&str>,
) -> Result<Manifest, Refusal> {
    match tickets.ask(name, uid, role, workdir) {
        Answer::Part(manifest) => {
            tracing::info!(
                actor = name,
                role = role.name(),
                generation = manifest.generation,
                "part of a launch handed out"
            );
            Ok(manifest)
        }
        Answer::Again(manifest) => {
            tracing::warn!(
                actor = name,
                role = role.name(),
                generation = manifest.generation,
                "part of a launch handed out again"
            );
            Ok(manifest)
        }
        Answer::Wait => Err(NOT_YET),
        Answer::NoTicket => Err((StatusCode::NOT_FOUND, "no start of the actor is under way")),
        Answer::OtherActor => Err(OTHER_ACTOR),
        // The report is in the log already.
        Answer::Refused(why) => Err((StatusCode::CONFLICT, why)),
    }
}

#[cfg(test)]
pub(crate) mod tests {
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;
    use tower::util::MapRequestLayer;

    use super::*;
    use crate::config::tests::example;
    use crate::jwt::tests::{Idp, claims, with};
    use crate::plan::Launch;
    use crate::tickets::tests::{launch, manifest};
    use crate::watch::Notice;
    use crate::{layout, shape};

    /// What the agent of the sandbox container names as the key of its TLS
    /// client. Not a key: the form only.
    const TLS_SPKI: &str = "3059301306072a8648ce3d020106082a8648ce3d030107034200";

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
        tickets: Arc<Tickets>,
        notices: Notices,
        /// The driver's key.
        key: SecretKey,
        idp: Idp,
        _dir: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        fixture_of(Idp::start().await)
    }

    fn fixture_of(idp: Idp) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let registry = Arc::new(Registry::open(dir.path().to_path_buf()).unwrap());
        registry.put("alice", "name-of-alice").unwrap();
        let tickets = Arc::new(Tickets::default());
        let notices = Notices::default();
        let key = SecretKey::generate();
        Fixture {
            key: key.clone(),
            app: router(Arc::new(Endpoint {
                atespace: "ws".to_string(),
                verifier: idp.verifier(),
                registry,
                tickets: tickets.clone(),
                notices: notices.clone(),
                key,
            })),
            tickets,
            notices,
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
        /// part that the agent of that container opens with the key of the
        /// question. The workload of the sandbox container starts in `/app`,
        /// and its agent names the key of its TLS client.
        async fn ask(&self, role: Role) -> Result<Manifest, (StatusCode, String)> {
            let workdir = (role == Role::Sandbox).then_some("/app");
            self.ask_in(role, workdir).await
        }

        async fn ask_in(
            &self,
            role: Role,
            workdir: Option<&str>,
        ) -> Result<Manifest, (StatusCode, String)> {
            let question = SecretKey::generate();
            let request = Request::Ask {
                key: question.public(),
                workdir: workdir.map(str::to_string),
                tls_spki: (role == Role::Sandbox).then(|| TLS_SPKI.to_string()),
            };
            let token = self.idp.token(&claims());
            match self.post(Some(&token), self.sealed(role, &request)).await {
                (StatusCode::OK, body) => {
                    Ok(Manifest::open(&body, &self.key.public(), &question, "u1", role).unwrap())
                }
                (status, body) => Err((status, String::from_utf8(body).unwrap())),
            }
        }

        /// The driver handed the part of the sandbox container out to
        /// nobody: it does that now.
        fn has_the_sandbox_part(&self, generation: &str) -> bool {
            self.tickets.ask("alice", "u1", Role::Sandbox, Some("/app"))
                == Answer::Part(manifest(generation, "sandbox"))
        }

        async fn report(&self, text: &str) -> StatusCode {
            let request = Request::Failed {
                generation: None,
                text: text.to_string(),
                code: None,
            };
            let token = self.idp.token(&claims());
            let sealed = self.sealed(Role::Sandbox, &request);
            self.post(Some(&token), sealed).await.0
        }
    }

    #[tokio::test]
    async fn only_the_token_of_a_sandbox_of_the_driver_gets_an_answer() {
        let fixture = fixture().await;
        let _start = fixture.tickets.put("alice", "u1", launch("g1")).unwrap();
        let question = Request::Ask {
            key: SecretKey::generate().public(),
            workdir: Some("/app".to_string()),
            tls_spki: Some(TLS_SPKI.to_string()),
        };
        let report = Request::Failed {
            generation: None,
            text: "no child".to_string(),
            code: None,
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
                let sealed = fixture.sealed(Role::Sandbox, request);
                let (answer, _) = fixture.post(token.as_deref(), sealed).await;
                assert_eq!(answer, status, "{token:?} {request:?}");
            }
        }
        // None of them made a report or took a part.
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert!(fixture.has_the_sandbox_part("g1"));
    }

    #[tokio::test]
    async fn a_request_in_no_box_of_an_agent_gets_nothing_and_changes_nothing() {
        let fixture = fixture().await;
        let _start = fixture.tickets.put("alice", "u1", launch("g2")).unwrap();
        let token = fixture.idp.token(&claims());
        let question = Request::Ask {
            key: SecretKey::generate().public(),
            workdir: Some("/app".to_string()),
            tls_spki: Some(TLS_SPKI.to_string()),
        };
        let report = Request::Failed {
            generation: Some("g2".to_string()),
            text: "no child".to_string(),
            code: None,
        };

        // Another process of the actor: the egress puts the token of the
        // actor on its request too, and it has no key of a container.
        let (driver, other) = (fixture.key.public(), SecretKey::generate());
        let sandbox = container_key(&fixture.key, Role::Sandbox);
        for request in [&question, &report] {
            for body in [
                br#"{"version":11,"actor":"u1","body":{"failed":{"generation":"g2","text":"no child"}}}"#
                    .to_vec(),
                request.seal("u1", &driver, &other),
                // The box of an agent of another driver.
                request.seal("u1", &other.public(), &sandbox),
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
        // None of them is a report, and none took a part.
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert!(fixture.has_the_sandbox_part("g2"));
    }

    #[tokio::test]
    async fn a_request_of_an_agent_of_another_actor_gets_nothing_and_changes_nothing() {
        let fixture = fixture().await;
        let _start = fixture.tickets.put("alice", "u1", launch("g2")).unwrap();
        let token = fixture.idp.token(&claims());
        let question = Request::Ask {
            key: SecretKey::generate().public(),
            workdir: Some("/app".to_string()),
            tls_spki: Some(TLS_SPKI.to_string()),
        };
        let report = Request::Failed {
            generation: None,
            text: "no child".to_string(),
            code: None,
        };

        // The keys of the containers are the same in each actor. Somebody
        // sends the request of an agent of actor `u2` again, with the token
        // of this one.
        let sandbox = container_key(&fixture.key, Role::Sandbox);
        let driver = fixture.key.public();
        for sealed in [
            question.seal("u2", &driver, &sandbox),
            report.seal("u2", &driver, &sandbox),
            // A box of that agent that holds no request of this version.
            manifest("g2", "sandbox").seal("u2", Role::Sandbox, &driver, &sandbox),
        ] {
            let (status, said) = fixture.post(Some(&token), sealed).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(
                String::from_utf8(said).unwrap(),
                "the request is of an agent of another actor"
            );
        }
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert!(fixture.has_the_sandbox_part("g2"));
    }

    #[tokio::test]
    async fn a_question_gets_the_part_of_its_container_in_a_box_for_its_key() {
        let fixture = fixture().await;
        let _start = fixture.tickets.put("alice", "u1", launch("g2")).unwrap();
        // The key of the box says which container asks.
        assert_eq!(
            fixture.ask(Role::Sandbox).await,
            Ok(manifest("g2", "sandbox"))
        );

        let question = SecretKey::generate();
        let request = Request::Ask {
            key: question.public(),
            workdir: None,
            tls_spki: None,
        };
        let token = fixture.idp.token(&claims());
        let sealed = fixture.sealed(Role::Supervisor, &request);
        let (status, sealed) = fixture.post(Some(&token), sealed).await;
        assert_eq!(status, StatusCode::OK);
        // A reader of the template and the egress have the keys of the
        // containers and not the key of the question.
        let driver = fixture.key.public();
        for other in [
            SecretKey::generate(),
            container_key(&fixture.key, Role::Supervisor),
            container_key(&fixture.key, Role::Sandbox),
        ] {
            assert!(Manifest::open(&sealed, &driver, &other, "u1", Role::Supervisor).is_err());
        }
        // The box names the actor of the token and the container of the key
        // that the question came in.
        let open = |actor, role| Manifest::open(&sealed, &driver, &question, actor, role);
        for (actor, role) in [("u2", Role::Supervisor), ("u1", Role::Sandbox)] {
            assert_eq!(
                open(actor, role).unwrap_err(),
                "the reply is for the supervisor container of actor u1"
            );
        }
        // The part names where the workload of the sandbox container starts.
        let part = launch("g2").supervisor_part("/app");
        assert_eq!(open("u1", Role::Supervisor), Ok(part.clone()));
        // The reply did not come to the agent: it asks again.
        assert_eq!(fixture.ask(Role::Supervisor).await, Ok(part));
    }

    #[tokio::test]
    async fn the_question_of_the_supervisor_waits_for_the_one_of_the_sandbox_container() {
        let fixture = fixture().await;
        // The keys of the IdP are there after it: the clock stops then.
        fixture.ask(Role::Supervisor).await.unwrap_err();
        tokio::time::pause();
        let start = fixture.tickets.put("alice", "u1", launch("g1")).unwrap();
        let began = tokio::time::Instant::now();
        let not_yet = (
            StatusCode::SERVICE_UNAVAILABLE,
            "the agent of the sandbox container did not ask yet".to_string(),
        );
        assert_eq!(fixture.ask(Role::Supervisor).await, Err(not_yet));
        assert!(began.elapsed() >= HOLD);

        // The question of the sandbox container ends the wait.
        let began = tokio::time::Instant::now();
        let supervisor = fixture.ask(Role::Supervisor);
        tokio::pin!(supervisor);
        let waits = tokio::time::timeout(HOLD / 2, &mut supervisor).await;
        assert!(waits.is_err(), "{waits:?}");
        assert_eq!(
            fixture.ask(Role::Sandbox).await,
            Ok(manifest("g1", "sandbox"))
        );
        assert_eq!(supervisor.await, Ok(launch("g1").supervisor_part("/app")));
        assert!(began.elapsed() < HOLD);

        // A directory that OpenShell takes as no workspace ends the start.
        drop(start);
        let start = fixture.tickets.put("alice", "u1", launch("g2")).unwrap();
        let began = tokio::time::Instant::now();
        let supervisor = fixture.ask(Role::Supervisor);
        tokio::pin!(supervisor);
        let waits = tokio::time::timeout(HOLD / 2, &mut supervisor).await;
        assert!(waits.is_err(), "{waits:?}");
        let refused = (
            StatusCode::CONFLICT,
            "the working directory of the container is no workspace".to_string(),
        );
        assert_eq!(
            fixture.ask_in(Role::Sandbox, Some("/proc/1")).await,
            Err(refused.clone())
        );
        assert_eq!(
            fixture.tickets.failed("alice", "u1").unwrap(),
            "the sandbox container: OCI WorkingDir '/proc/1' conflicts with OCI runtime mount '/proc'"
        );
        let over = (
            StatusCode::CONFLICT,
            "a container of this start has no child".to_string(),
        );
        assert_eq!(supervisor.await, Err(over));
        assert!(began.elapsed() < HOLD);

        // So does another directory than the one of the first start.
        drop(start);
        let _start = fixture.tickets.put("alice", "u1", launch("g3")).unwrap();
        assert_eq!(
            fixture.ask_in(Role::Sandbox, Some("/srv")).await,
            Err(refused)
        );
        assert_eq!(
            fixture.tickets.failed("alice", "u1").unwrap(),
            "the sandbox container: the working directory '/srv' is not the one of the first start"
        );
    }

    #[tokio::test]
    async fn a_question_with_no_start_under_way_gets_nothing() {
        let fixture = fixture().await;
        let no_start = Err((
            StatusCode::NOT_FOUND,
            "no start of the actor is under way".to_string(),
        ));
        assert_eq!(fixture.ask(Role::Sandbox).await, no_start);
        // A start that ended.
        drop(fixture.tickets.put("alice", "u1", launch("g2")).unwrap());
        assert_eq!(fixture.ask(Role::Supervisor).await, no_start);
    }

    #[tokio::test]
    async fn a_report_is_why_the_container_has_no_child() {
        let fixture = fixture().await;
        let failed = || fixture.tickets.failed("alice", "u1");
        let mut notices = fixture.notices.subscribe();
        let start = fixture.tickets.put("alice", "u1", launch("g1")).unwrap();
        assert_eq!(fixture.report("the child ended").await, StatusCode::OK);
        assert_eq!(failed().unwrap(), "the sandbox container: the child ended");
        // The watch loops have the first report of the start, one time.
        assert_eq!(fixture.report("a later text").await, StatusCode::OK);
        let Ok(Notice::Platform(of)) = notices.try_recv() else {
            panic!("a platform event");
        };
        let event = of.event.unwrap();
        assert!(event.event_time.is_some());
        assert_eq!(
            [&of.sandbox_id, &event.source, &event.r#type, &event.reason],
            ["alice", "substrate", "Warning", "NoChild"]
        );
        assert_eq!(event.message, "the sandbox container: the child ended");
        assert!(notices.try_recv().is_err());
        // The agent of the other container ends the wakeup at a 409.
        let over = (
            StatusCode::CONFLICT,
            "a container of this start has no child".to_string(),
        );
        assert_eq!(fixture.ask(Role::Supervisor).await, Err(over));
        drop(start);

        fixture.tickets.forget("alice");
        assert_eq!(fixture.report(&"x".repeat(2000)).await, StatusCode::OK);
        assert_eq!(failed().unwrap().chars().count(), TEXT_LIMIT);

        // A box of an agent that holds no request of this version: here
        // a reply.
        fixture.tickets.forget("alice");
        let token = fixture.idp.token(&claims());
        let sandbox = container_key(&fixture.key, Role::Sandbox);
        let no_request =
            manifest("g1", "sandbox").seal("u1", Role::Sandbox, &fixture.key.public(), &sandbox);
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

    #[tokio::test]
    async fn the_status_of_a_supervisor_that_refused_the_workdir_is_the_text_of_openshell() {
        let fixture = fixture().await;
        let token = fixture.idp.token(&claims());
        let report = Request::Failed {
            generation: None,
            text: "the child ended (exit status: 78)".to_string(),
            code: Some(SUPERVISOR_EXIT_WORKSPACE_VALIDATION_FAILED),
        };
        // The child of the sandbox container is not the supervisor.
        for (role, text) in [
            (
                Role::Sandbox,
                "the sandbox container: the child ended (exit status: 78)",
            ),
            (Role::Supervisor, WORKSPACE_VALIDATION_FAILED_MESSAGE),
        ] {
            fixture.tickets.forget("alice");
            let sealed = fixture.sealed(role, &report);
            assert_eq!(fixture.post(Some(&token), sealed).await.0, StatusCode::OK);
            assert_eq!(fixture.tickets.failed("alice", "u1").unwrap(), text);
        }
    }

    #[tokio::test]
    async fn a_request_gets_503_when_the_keys_of_the_idp_do_not_come() {
        let fixture = fixture_of(Idp::start().await.down());
        let token = fixture.idp.token(&claims());
        assert_eq!(
            fixture.post(Some(&token), Vec::new()).await.0,
            StatusCode::SERVICE_UNAVAILABLE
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

    /// A certificate that names `name` and signs itself, and its key, in PEM.
    fn certificate(name: &str) -> (String, String) {
        let made = rcgen::generate_simple_self_signed([name.to_string()]).unwrap();
        (made.cert.pem(), made.signing_key.serialize_pem())
    }

    /// `app` behind the listener of the endpoint, with a certificate for
    /// `name`: the port, and the certificate.
    pub(crate) async fn serve(app: Router, name: &str) -> (u16, String) {
        let (certificate, key) = certificate(name);
        let tls = tls(certificate.as_bytes(), key.as_bytes(), name).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let listener = Listener::new(listener, tls).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (port, certificate)
    }

    #[tokio::test]
    async fn the_endpoint_answers_over_tls_only() {
        let fixture = fixture().await;
        let (port, certificate) = serve(fixture.app.clone(), "driver.test").await;
        // A peer that sends nothing holds no other one.
        let _silent = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();

        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .add_root_certificate(reqwest::Certificate::from_pem(certificate.as_bytes()).unwrap())
            .resolve("driver.test", ([127, 0, 0, 1], port).into())
            .build()
            .unwrap();
        let url = format!("https://driver.test:{port}{}", wire::PATH);
        // Sooner than the handshake of the silent peer ends.
        let answer = tokio::time::timeout(HANDSHAKE / 2, client.post(url).send())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            answer.text().await.unwrap(),
            "the request has no bearer token"
        );

        let mut plain = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let request = format!(
            "POST {} HTTP/1.1\r\nHost: driver.test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            wire::PATH
        );
        plain.write_all(request.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        // The driver ends the connection, which can be an error here.
        let _ = plain.read_to_end(&mut answer).await;
        assert!(
            !answer.starts_with(b"HTTP/"),
            "{}",
            String::from_utf8_lossy(&answer)
        );
    }

    #[test]
    fn the_certificate_of_the_endpoint_names_the_host_of_the_agents() {
        let (certificate, key) = certificate("driver.test");
        let tls = |host| tls(certificate.as_bytes(), key.as_bytes(), host);
        assert!(tls("driver.test").is_ok());
        let err = tls("other.test").unwrap_err();
        assert!(
            err.starts_with("the certificate does not name other.test"),
            "{err}"
        );
    }

    /// The agent binary of `agent/` in the supervisor role, in a process
    /// group of its own with each child that it starts.
    struct Agent {
        process: Child,
        probe_port: u16,
    }

    impl Agent {
        /// `actor_uid` is the file where Substrate writes the uid of the
        /// actor, and `egress_ca` the one with the CA of its egress.
        fn start(endpoint: u16, driver: &SecretKey, actor_uid: &Path, egress_ca: &Path) -> Self {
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
                .arg("--egress-ca-file")
                .arg(egress_ca)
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
    /// the token of the actor on each request, as Substrate's egress does,
    /// and the agent takes the driver's certificate for the one of the egress.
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
        let (port, certificate) = serve(fixture.app.clone().layer(egress), "127.0.0.1").await;

        // The supervisor of the launch writes its process id.
        let dir = tempfile::tempdir().unwrap();
        let egress_ca = dir.path().join("egress-ca.pem");
        std::fs::write(&egress_ca, certificate).unwrap();
        let file = dir.path().join("child");
        let supervisor = Manifest {
            argv: ["/bin/sh", "-c", r#"echo $$ > "$0"; exec sleep 600"#]
                .map(str::to_string)
                .into_iter()
                .chain([file.to_str().unwrap().to_string()])
                .collect(),
            ..manifest("g1", "")
        };
        let launch = Launch {
            supervisor,
            ..launch("g1")
        };

        // No start is under way: the probe gets no 200.
        let actor_uid = dir.path().join("actor-uid");
        std::fs::write(&actor_uid, "u1").unwrap();
        let agent = Agent::start(port, &fixture.key, &actor_uid, &egress_ca);
        until("the agent listens", || agent.probe().is_some());
        assert_eq!(agent.probe(), Some(503));

        let _start = fixture.tickets.put("alice", "u1", launch).unwrap();
        // The agent of the sandbox container says where the workload starts.
        fixture.ask(Role::Sandbox).await.unwrap();
        agent.wake();
        let written = || {
            std::fs::read_to_string(&file)
                .ok()
                .filter(|pid| pid.ends_with('\n'))
        };
        until("the child writes its process id", || written().is_some());
        let child: i32 = written().unwrap().trim_end().parse().unwrap();
        assert!(runs(child));

        // The child ends: the driver has the report of the agent.
        // SAFETY: kill takes two integers.
        unsafe { libc::kill(child, libc::SIGKILL) };
        until("the agent reports the child", || {
            fixture.tickets.failed("alice", "u1").is_some()
        });
        assert_eq!(
            fixture.tickets.failed("alice", "u1").unwrap(),
            "the supervisor container: the child ended (signal: 9 (SIGKILL))"
        );
    }
}
