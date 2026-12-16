// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The endpoint of the agents, over TLS only. An agent POSTs a
//! `wire::Request` in a box from the key of its container. Substrate's egress
//! ends the agent's TLS, puts the actor's token on the request and sends it
//! over TLS to the driver, whose certificate it verifies. The token says
//! which actor sends the request, and the key says that its agent sends it.
//! The key is the same in each actor, so the box names the actor too. The
//! answer to a question is in a box to the key of the question, and that box
//! names the actor.
//!
//! The first question of a boot begins the launch of the sandbox's instance
//! in the supervisor pool (`launches`), in a task of its own: the launch goes
//! on when the request of the agent ends. Each question of the boot gets the
//! manifest of that one launch.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::client::verify_server_name;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::server::ParsedCertificate;
use tokio_rustls::server::TlsStream;
use wire::{Request, SecretKey};

use crate::jwt::{self, ActorJwtVerifier};
use crate::launches::Launches;
use crate::plan::Launch;
use crate::registry::Registry;
use crate::tickets::{self, Answer, Cause, Outcome, Reported, Tickets};
use crate::watch::{Notices, TEXT_LIMIT};
use crate::{keys, leaf, plan};

/// A question waits this long for the launch of its boot. The agent asks
/// again after a 503, and waits 10 s for an answer.
const HOLD: Duration = Duration::from_secs(6);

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
    /// Where the launch of a boot goes.
    pub launches: Arc<Launches>,
    /// The watch loops get the first report of a start as a platform event.
    pub notices: Notices,
    /// Each agent has the public half: it seals each request to it and
    /// takes a reply from it only. The key of the agent is made from it.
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
    let (chain, key) = identity(chain, key, host)?;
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

/// A certificate chain and the key of its first certificate, which names
/// `host`, both from PEM.
pub(crate) fn identity(
    chain: &[u8],
    key: &[u8],
    host: &str,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), String> {
    let chain = CertificateDer::pem_slice_iter(chain)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("the certificate chain: {e}"))?;
    let leaf = chain.first().ok_or("the certificate chain is empty")?;
    let leaf = ParsedCertificate::try_from(leaf).map_err(|e| format!("the certificate: {e}"))?;
    let name = ServerName::try_from(host).map_err(|e| format!("the name {host}: {e}"))?;
    verify_server_name(&leaf, &name)
        .map_err(|e| format!("the certificate does not name {host}: {e}"))?;
    let key = PrivateKeyDer::from_pem_slice(key).map_err(|e| format!("the key: {e}"))?;
    Ok((chain, key))
}

/// A listener of `axum::serve` that hands out a connection after its TLS
/// handshake. Its task has the socket and ends when the `Listener` is gone:
/// the port is free then.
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
                let (stream, peer) = tokio::select! {
                    // When both are ready, no handshake starts.
                    biased;
                    () = sender.closed() => return,
                    connection = axum::serve::Listener::accept(&mut listener) => connection,
                };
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
        accepted.expect("the accept task runs as long as its listener")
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

const UNDER_WAY: Refusal = (
    StatusCode::SERVICE_UNAVAILABLE,
    "the launch of this boot is under way",
);

const NO_START: Refusal = (StatusCode::NOT_FOUND, "no start of the actor is under way");

/// The agent says its report again in 30 s, and its wakeup probe gets no
/// 200 for it.
const NO_BOOT: Refusal = (
    StatusCode::NOT_FOUND,
    "the report is of no start that is under way and of no boot that runs",
);

/// The agent says its report again in 1 s.
const STOPPING: Refusal = (
    StatusCode::SERVICE_UNAVAILABLE,
    "the driver cannot take this report yet: send it again",
);

/// The agent says its report, or asks, again in 1 s.
const UNKEPT: Refusal = (
    StatusCode::SERVICE_UNAVAILABLE,
    "the driver did not keep why the container has no child: send it again",
);

const NO_KEY: &str = "the question names no working directory or no key of a TLS client";
const NO_WORKSPACE: &str = "the working directory of the container is no workspace";

/// The agent asks again.
const NO_CHECK: Refusal = (
    StatusCode::SERVICE_UNAVAILABLE,
    "the driver could not check the key of the TLS client",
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
    async fn answer(self: &Arc<Self>, headers: &HeaderMap, body: Body) -> Result<Vec<u8>, Refusal> {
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
        // the agent has the key of its container.
        let container = keys::agent(&self.key).public();
        let Some((from, request)) = Request::open(&body, &container, &self.key) else {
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
            Ok(Request::Ask {
                key,
                workdir,
                tls_spki,
            }) => {
                let refuse = |why: &str, answer| self.refuse(name, &uid, None, why, answer);
                let (Some(workdir), Some(tls_spki)) = (workdir, tls_spki) else {
                    return Err(refuse(NO_KEY, NO_KEY));
                };
                let tls_key =
                    leaf::spki_der(&tls_spki).map_err(|err| self.key_error(name, &uid, err))?;
                let workdir =
                    plan::workspace_root(&workdir).map_err(|why| refuse(&why, NO_WORKSPACE))?;
                let keep = || self.keep_workdir(name, &workdir);
                let tls_spki = tls_key.tls_spki();
                let asked = self.tickets.ask(name, &uid, &workdir, &tls_spki, keep);
                let (launch, mut outcome) = match asked {
                    Answer::First { launch, outcome } => {
                        let result = outcome.subscribe();
                        self.boot(name, &uid, launch.clone(), workdir, tls_key, outcome);
                        (launch, result)
                    }
                    Answer::Known { launch, outcome } => (launch, outcome),
                    Answer::NoTicket => return Err(NO_START),
                    Answer::OtherActor => return Err(OTHER_ACTOR),
                    // The report is in the log already.
                    Answer::Refused(why) => return Err((StatusCode::CONFLICT, why)),
                    Answer::OtherQuestion(of) => {
                        let why = tickets::OTHER_QUESTION;
                        return Err(self.refuse(name, &uid, Some(&of), why, why));
                    }
                    Answer::NoWorkdir(of, why) => {
                        return Err(self.refuse(name, &uid, Some(&of), &why, NO_WORKSPACE));
                    }
                };
                let launched = tokio::time::timeout(HOLD, outcome.wait_for(Option::is_some)).await;
                let launched = launched.map(|held| held.map(|launched| launched.clone()));
                let Ok(Ok(Some(launched))) = launched else {
                    return Err(UNDER_WAY);
                };
                let text = match launched {
                    Ok(manifest) => {
                        tracing::info!(
                            actor = name,
                            generation = manifest.generation,
                            "manifest of a launch handed out"
                        );
                        return Ok(manifest.seal(&uid, &key, &self.key));
                    }
                    Err(text) => text,
                };
                // The launch gave no manifest: the report of its start.
                // Each question keeps it for that launch, so one that
                // comes after a write that failed keeps it then. The pool
                // gets no other launch.
                let kept = |cause: Cause<'_>, text: String| self.kept(name, &uid, cause, &text);
                let keep = |text| self.tickets.launch_failed(name, &uid, &launch, text, kept);
                match self.no_child(name, &text, false, keep) {
                    Reported::First | Reported::Known => {
                        Err((StatusCode::CONFLICT, tickets::NO_CHILD))
                    }
                    Reported::Unkept => Err(UNKEPT),
                    // The start of the launch ended, and the driver has no
                    // report: the agent asks again.
                    _ => Err(NO_START),
                }
            }
            Ok(Request::Failed {
                generation, text, ..
            }) => {
                let text = format!("the sandbox container: {text}");
                let (tickets, about) = (&self.tickets, generation.as_deref());
                let kept = |cause: Cause<'_>, text: String| self.kept(name, &uid, cause, &text);
                let keep = |text| tickets.report(name, &uid, about, text, kept);
                // The wakeup probe of the agent gets its 200 after a 200
                // here only: the registry has the cause then.
                match self.no_child(name, &text, false, keep) {
                    Reported::First | Reported::Known => Ok(Vec::new()),
                    Reported::Stopping => Err(STOPPING),
                    Reported::Unkept => Err(UNKEPT),
                    Reported::NoBoot => Err(NO_BOOT),
                    Reported::OtherActor => Err(OTHER_ACTOR),
                }
            }
            // An agent of another version says so here, and the driver
            // shows it as the reason that the start fails.
            Err(err) => {
                let text = format!("the agent's request: {err}");
                self.no_child(name, &text, true, |text| {
                    let kept = |cause: Cause<'_>, text: String| self.kept(name, &uid, cause, &text);
                    self.tickets.refused(name, &uid, text, kept)
                });
                Err((
                    StatusCode::BAD_REQUEST,
                    "the request is no message of this version",
                ))
            }
        }
    }

    /// The driver refuses a question with the reason `why`, and the agent
    /// gets `answer`. The start with the launch `of`, whose ticket refused
    /// the question, fails with the reason. With no launch, the driver
    /// refused before it asked for the ticket, and the start whose boot
    /// began fails. A question of no such start is no report, and gets the
    /// answer of one with no ticket.
    fn refuse(
        &self,
        name: &str,
        uid: &str,
        of: Option<&Launch>,
        why: &str,
        answer: &'static str,
    ) -> Refusal {
        let text = format!("the sandbox container: {why}");
        let kept = |cause: Cause<'_>, text: String| self.kept(name, uid, cause, &text);
        let keep = |text| match of {
            Some(launch) => self.tickets.launch_failed(name, uid, launch, text, kept),
            None => self.tickets.refused(name, uid, text, kept),
        };
        match self.no_child(name, &text, true, keep) {
            Reported::NoBoot => NO_START,
            Reported::OtherActor => OTHER_ACTOR,
            Reported::Unkept => UNKEPT,
            _ => (StatusCode::CONFLICT, answer),
        }
    }

    /// `Launches::keep`: the registry has the cause that an agent of the
    /// actor reports before the tickets and the answer to the agent do.
    fn kept(&self, name: &str, uid: &str, cause: Cause<'_>, text: &str) -> Reported {
        self.launches.keep(name, uid, cause, text)
    }

    /// The answer to a question whose key `leaf::spki_der` did not take.
    fn key_error(&self, name: &str, uid: &str, err: leaf::KeyError) -> Refusal {
        match err {
            leaf::KeyError::Refused(why) => self.refuse(name, uid, None, why, why),
            // No report: the start goes on.
            leaf::KeyError::Unchecked => {
                tracing::warn!(
                    actor = name,
                    "agent question whose key the driver could not check"
                );
                NO_CHECK
            }
        }
    }

    /// The launch of the boot of the actor `(name, uid)`, whose agent asked
    /// first. `outcome` gets the manifest with the lock of the tickets
    /// (`Launches::launch`). A launch with no manifest is the report of its
    /// start, while that start is under way: `outcome` gets its text, and
    /// each question that reads it keeps it.
    fn boot(
        self: &Arc<Self>,
        name: &str,
        uid: &str,
        launch: Box<Launch>,
        workdir: String,
        key: leaf::ClientKey,
        outcome: watch::Sender<Outcome>,
    ) {
        let (endpoint, name, uid) = (self.clone(), name.to_string(), uid.to_string());
        tokio::spawn(async move {
            let launches = &endpoint.launches;
            let publish = |manifest: &wire::Manifest| {
                outcome.send_replace(Some(Ok(manifest.clone())));
            };
            let launched = launches.launch(&name, &uid, &launch, &workdir, &key, publish);
            if let Err(text) = launched.await {
                outcome.send_replace(Some(Err(text)));
            }
        });
    }

    /// Keeps `root` as the workspace of the sandbox `name`. Each start has
    /// the workspace of the first one: the workload can put a link in the
    /// place of its working directory, and the next start would take the
    /// directory behind the link.
    fn keep_workdir(&self, name: &str, root: &str) -> Result<(), String> {
        match self.registry.keep_workdir(name, root) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "the working directory '{root}' is not the one of the first start"
            )),
            Err(err) => Err(format!(
                "the driver did not keep the working directory: {err}"
            )),
        }
    }

    /// A container of the actor `name` has no child, and `text` says why.
    /// `keep` gives it to the tickets, and the registry has it first. The
    /// watch loops get the first one that the driver keeps for a start or
    /// for a boot.
    ///
    /// What the driver does not keep is a warning, but for what an agent
    /// says again each second: a report during a stop of its boot, and a
    /// `question` that the driver refuses.
    fn no_child(
        &self,
        name: &str,
        text: &str,
        question: bool,
        keep: impl FnOnce(String) -> Reported,
    ) -> Reported {
        let text: String = text.chars().take(TEXT_LIMIT).collect();
        let reported = keep(text.clone());
        match reported {
            Reported::First | Reported::Known => {
                tracing::warn!(actor = name, text, "a container has no child");
            }
            Reported::Stopping => {
                tracing::debug!(actor = name, text, "a report of no child during a stop");
            }
            Reported::NoBoot if question => {
                tracing::debug!(actor = name, text, "a refused question of no start");
            }
            _ => tracing::warn!(
                actor = name,
                text,
                why = ?reported,
                "a report of no child that the driver does not keep"
            ),
        }
        if reported == Reported::First {
            self.notices.event(name, "Warning", NO_CHILD, text);
        }
        reported
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;
    use std::path::Path;
    use std::process::{Child, Command};
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    use axum::body::Bytes;
    use axum::http::{HeaderValue, Request as HttpRequest};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;
    use tower::util::MapRequestLayer;
    use wire::Manifest;

    use super::*;
    use crate::config::tests::example;
    use crate::jwt::tests::{Idp, claims, with};
    use crate::launches::tests::{Pooled, pooled_with, running};
    use crate::leaf::tests::client_key;
    use crate::plan::tests::launch_of;
    use crate::registry::{LaunchState, Launched};
    use crate::shape;
    use crate::tickets::Start;
    use crate::tickets::tests::manifest;
    use crate::watch::Notice;

    /// The key in the environment of the container of a template of the
    /// driver with the key `driver`.
    fn container_key(driver: &SecretKey) -> SecretKey {
        let config = example();
        let template = shape::template(&config, driver, "image@sha256:i", config.size.default);
        let [container] = template.containers.as_slice() else {
            panic!("the template has one container");
        };
        let [variable] = container.env.as_slice() else {
            panic!("the environment has the key only");
        };
        assert_eq!(variable.name, wire::KEY_ENV);
        variable.value.parse().unwrap()
    }

    /// The endpoint of atespace `ws` with the sandbox `alice`. The token of
    /// `claims()` is the one of actor `ws/alice`, uid `u1`.
    struct Fixture {
        app: Router,
        endpoint: Arc<Endpoint>,
        tickets: Arc<Tickets>,
        registry: Arc<Registry>,
        notices: Notices,
        pooled: Pooled,
        /// The driver's key.
        key: SecretKey,
        /// The `tls_spki` of the agent of `alice`.
        spki: String,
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
        let pooled = pooled_with(registry.clone(), tickets.clone(), notices.clone());
        let key = SecretKey::generate();
        let endpoint = Arc::new(Endpoint {
            atespace: "ws".to_string(),
            verifier: idp.verifier(),
            registry: registry.clone(),
            tickets: tickets.clone(),
            launches: pooled.launches.clone(),
            notices: notices.clone(),
            key: key.clone(),
        });
        Fixture {
            key,
            app: router(endpoint.clone()),
            endpoint,
            tickets,
            registry,
            notices,
            pooled,
            spki: client_key().1,
            idp,
            _dir: dir,
        }
    }

    type Answered = Result<Manifest, (StatusCode, String)>;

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

        /// `request` in the box of the agent of actor `ws/alice`.
        fn sealed(&self, request: &Request) -> Vec<u8> {
            request.seal("u1", &self.key.public(), &container_key(&self.key))
        }

        /// A start of `alice` for the gateway's generation, whose boot
        /// began.
        fn start(&self, generation: &str) -> Start<'_> {
            let launch = launch_of("alice", generation);
            let start = self.tickets.put("alice", "u1", launch, || true).unwrap();
            start.arm();
            start
        }

        /// A question of the agent of actor `ws/alice`, whose workload
        /// starts in `/app`.
        fn question(&self) -> Request {
            Request::Ask {
                key: SecretKey::generate().public(),
                workdir: Some("/app".to_string()),
                tls_spki: Some(self.spki.clone()),
            }
        }

        /// The question of the agent, as actor `ws/alice`, and the manifest
        /// that the agent opens with the key of the question.
        async fn ask(&self) -> Answered {
            self.ask_with(Some("/app"), Some(&self.spki)).await
        }

        async fn ask_with(&self, workdir: Option<&str>, tls_spki: Option<&str>) -> Answered {
            let question = SecretKey::generate();
            let request = Request::Ask {
                key: question.public(),
                workdir: workdir.map(str::to_string),
                tls_spki: tls_spki.map(str::to_string),
            };
            let token = self.idp.token(&claims());
            match self.post(Some(&token), self.sealed(&request)).await {
                (StatusCode::OK, body) => {
                    let driver = self.key.public();
                    Ok(Manifest::open(&body, &driver, &question, "u1").unwrap())
                }
                (status, body) => Err((status, String::from_utf8(body).unwrap())),
            }
        }

        /// No question took the launch of the start, and no launch began.
        fn no_question_took_the_launch(&self) -> bool {
            let answer = self
                .tickets
                .ask("alice", "u1", "/app", &self.spki, || Ok(()));
            matches!(answer, Answer::First { .. }) && self.registry.launch("alice").is_none()
        }

        /// The registration that the pool has for the route.
        fn registration(&self, route: &str) -> Vec<u8> {
            let controller = self.pooled.supervision.controller();
            controller.assignment(route).unwrap().launch_material
        }

        /// A report of the agent of actor `ws/alice` that names no
        /// generation.
        async fn report(&self, text: &str) -> StatusCode {
            self.report_of(None, text).await
        }

        /// A report of the agent of actor `ws/alice` about its child of
        /// `generation`.
        /// Why the sandbox of the actor `u1` of `alice` failed, as the
        /// registry has it.
        fn cause(&self) -> Option<String> {
            let view = self.registry.view("alice")?;
            view.kept_cause("u1").map(|failed| failed.text.clone())
        }

        async fn report_of(&self, generation: Option<&str>, text: &str) -> StatusCode {
            let request = Request::Failed {
                generation: generation.map(str::to_string),
                text: text.to_string(),
                code: None,
            };
            let token = self.idp.token(&claims());
            self.post(Some(&token), self.sealed(&request)).await.0
        }
    }

    fn refused(status: StatusCode, text: &str) -> Answered {
        Err((status, text.to_string()))
    }

    #[tokio::test]
    async fn only_the_token_of_a_sandbox_of_the_driver_gets_an_answer() {
        let fixture = fixture().await;
        let _start = fixture.start("g1");
        let question = fixture.question();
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
                let sealed = fixture.sealed(request);
                let (answer, _) = fixture.post(token.as_deref(), sealed).await;
                assert_eq!(answer, status, "{token:?} {request:?}");
            }
        }
        // None of them made a report or began a launch.
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert!(fixture.no_question_took_the_launch());
    }

    #[tokio::test]
    async fn a_request_in_no_box_of_an_agent_gets_nothing_and_changes_nothing() {
        let fixture = fixture().await;
        let _start = fixture.start("g2");
        let token = fixture.idp.token(&claims());
        let question = fixture.question();
        let report = Request::Failed {
            generation: None,
            text: "no child".to_string(),
            code: None,
        };

        // Another process of the actor: the egress puts the token of the
        // actor on its request too, and it has no key of a container.
        let (driver, other) = (fixture.key.public(), SecretKey::generate());
        let sandbox = container_key(&fixture.key);
        for request in [&question, &report] {
            for body in [
                br#"{"version":13,"actor":"u1","body":{"failed":{"generation":"g2","text":"no child"}}}"#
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
        // None of them is a report, and none began a launch.
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert!(fixture.no_question_took_the_launch());
    }

    #[tokio::test]
    async fn a_request_of_an_agent_of_another_actor_gets_nothing_and_changes_nothing() {
        let fixture = fixture().await;
        let _start = fixture.start("g2");
        let token = fixture.idp.token(&claims());
        let question = fixture.question();
        let report = Request::Failed {
            generation: None,
            text: "no child".to_string(),
            code: None,
        };

        // The key of the container is the same in each actor. Somebody
        // sends the request of the agent of actor `u2` again, with the
        // token of this one.
        let sandbox = container_key(&fixture.key);
        let driver = fixture.key.public();
        for sealed in [
            question.seal("u2", &driver, &sandbox),
            report.seal("u2", &driver, &sandbox),
            // A box of that agent that holds no request of this version.
            manifest("g2", "sandbox").seal("u2", &driver, &sandbox),
        ] {
            let (status, said) = fixture.post(Some(&token), sealed).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(
                String::from_utf8(said).unwrap(),
                "the request is of an agent of another actor"
            );
        }
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert!(fixture.no_question_took_the_launch());
    }

    #[tokio::test]
    async fn the_first_question_of_a_boot_launches_and_each_one_gets_the_same_manifest() {
        let fixture = fixture().await;
        let start = fixture.start("g2");
        let mut notices = fixture.notices.subscribe();

        let question = SecretKey::generate();
        let request = Request::Ask {
            key: question.public(),
            workdir: Some("/app".to_string()),
            tls_spki: Some(fixture.spki.clone()),
        };
        let token = fixture.idp.token(&claims());
        let (status, sealed) = fixture.post(Some(&token), fixture.sealed(&request)).await;
        assert_eq!(status, StatusCode::OK);
        // A reader of the template and the egress have the key of the
        // container and not the key of the question.
        let driver = fixture.key.public();
        for other in [SecretKey::generate(), container_key(&fixture.key)] {
            assert!(Manifest::open(&sealed, &driver, &other, "u1").is_err());
        }
        // The box names the actor of the token.
        let open = |actor| Manifest::open(&sealed, &driver, &question, actor);
        assert_eq!(open("u2").unwrap_err(), "the reply is for actor u1");
        let manifest = open("u1").unwrap();
        assert!(start.taken());

        // The launch of the boot: the record, and the registration of the
        // pool with the directory of the workload.
        let record = fixture.registry.launch("alice").unwrap();
        assert_eq!(record.state, LaunchState::Launched);
        assert_eq!(record.generation, manifest.generation);
        assert_eq!(
            (record.tls_spki.as_str(), record.workdir.as_str()),
            (fixture.spki.as_str(), "/app")
        );
        let registration = fixture.registration(&record.route);
        // The certificate of the relay is for the key of the question.
        let chain = &fixture.pooled.agents_ca.0;
        crate::leaf::tests::verify_client(chain, &manifest.relay.cert_pem).unwrap();

        // The reply did not come to the agent: it asks again, with another
        // key for the reply, and gets the same manifest. The pool has the
        // registration of the first question.
        for _ in 0..2 {
            assert_eq!(fixture.ask().await, Ok(manifest.clone()));
        }
        assert_eq!(fixture.registry.launch("alice"), Some(record.clone()));
        assert_eq!(fixture.registration(&record.route), registration);
        let controller = fixture.pooled.supervision.controller();
        assert_eq!(controller.assignments().len(), 1);
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert!(notices.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_question_that_the_driver_refuses_before_the_manifest_is_the_report_of_the_start() {
        let fixture = fixture().await;
        // The keys of the IdP are there after it: the clock stops then.
        fixture.ask().await.unwrap_err();
        tokio::time::pause();
        let delay = &fixture.pooled.placement.delay_ms;
        delay.store(2_000, Ordering::Relaxed);
        let start = fixture.start("g1");
        // The first question waits for the launch of the boot.
        let first = fixture.ask();
        tokio::pin!(first);
        let held = tokio::time::timeout(Duration::from_secs(1), &mut first).await;
        assert!(held.is_err(), "{held:?}");
        let record = fixture.registry.launch("alice").unwrap();
        assert_eq!(record.state, LaunchState::Launching);

        let other = client_key().1;
        assert_eq!(
            fixture.ask_with(Some("/app"), Some(&other)).await,
            refused(StatusCode::CONFLICT, tickets::OTHER_QUESTION)
        );
        // The start fails with the reason, which the registry has too. Its
        // launch is over, and no manifest comes after the reason.
        let reason = format!("the sandbox container: {}", tickets::OTHER_QUESTION);
        assert_eq!(fixture.tickets.failed("alice", "u1"), Some(reason.clone()));
        assert_eq!(fixture.cause(), Some(reason));
        let over = Launched {
            state: LaunchState::Retired,
            ..record
        };
        assert_eq!(fixture.registry.launch("alice"), Some(over.clone()));
        assert!(fixture.pooled.withdrawn(&over.route));
        let no_child = refused(StatusCode::CONFLICT, tickets::NO_CHILD);
        assert_eq!(first.await, no_child);
        assert!(!start.taken());
        assert_eq!(fixture.ask().await, no_child);
        assert_eq!(fixture.registry.launch("alice"), Some(over));
    }

    #[tokio::test]
    async fn a_question_that_the_driver_refuses_after_the_manifest_changes_nothing() {
        let fixture = fixture().await;
        let mut notices = fixture.notices.subscribe();
        let start = fixture.start("g1");
        let manifest = fixture.ask().await.unwrap();
        assert_eq!(manifest.relay.listen, crate::layout::CONTROL_ADDRESS);
        let record = fixture.registry.launch("alice").unwrap();
        let no_start = refused(StatusCode::NOT_FOUND, "no start of the actor is under way");
        let token = fixture.idp.token(&claims());

        // Another key, another directory, a question that the driver
        // refuses before it asks for the ticket, and a box that holds no
        // request of this version.
        let other = client_key().1;
        for (workdir, tls_spki) in [
            (Some("/app"), Some(other.as_str())),
            (Some("/srv"), Some(fixture.spki.as_str())),
            (None, Some(fixture.spki.as_str())),
            (Some("/app"), Some("")),
        ] {
            let answered = fixture.ask_with(workdir, tls_spki).await;
            assert_eq!(answered, no_start, "{workdir:?} {tls_spki:?}");
        }
        let sandbox = container_key(&fixture.key);
        let no_request = manifest.seal("u1", &fixture.key.public(), &sandbox);
        assert_eq!(
            fixture.post(Some(&token), no_request).await.0,
            StatusCode::BAD_REQUEST
        );
        // No cause, and the boot is as it was. The same question gets the
        // manifest again.
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert_eq!(fixture.cause(), None);
        assert_eq!(fixture.registry.launch("alice"), Some(record.clone()));
        assert!(!fixture.pooled.withdrawn(&record.route));
        assert!(notices.try_recv().is_err());
        assert_eq!(fixture.ask().await, Ok(manifest.clone()));
        assert!(start.taken());

        // A report that names the generation of the manifest is the cause
        // of the start still.
        let about = Some(manifest.generation.as_str());
        assert_eq!(
            fixture.report_of(about, "the child ended").await,
            StatusCode::OK
        );
        assert_eq!(
            fixture.cause().unwrap(),
            "the sandbox container: the child ended"
        );
        assert_eq!(fixture.pooled.state("alice"), LaunchState::Retired);
        assert!(fixture.pooled.withdrawn(&record.route));
        assert_eq!(
            fixture.ask().await,
            refused(StatusCode::CONFLICT, tickets::NO_CHILD)
        );
    }

    #[tokio::test]
    async fn a_question_names_a_workspace_and_the_key_of_a_p256_client() {
        let fixture = fixture().await;
        let failed = || fixture.tickets.failed("alice", "u1").unwrap();
        let no_workspace = "the working directory of the container is no workspace";
        let no_p256 = "the key of the TLS client is not the SubjectPublicKeyInfo of a P-256 key";
        let ed25519 = crate::leaf::hex(&rcgen::PublicKeyData::subject_public_key_info(
            &rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap(),
        ));
        for (workdir, tls_spki, answer, report) in [
            (
                None,
                Some(fixture.spki.as_str()),
                NO_KEY,
                NO_KEY.to_string(),
            ),
            (Some("/app"), None, NO_KEY, NO_KEY.to_string()),
            (
                Some("/app"),
                Some(ed25519.as_str()),
                no_p256,
                no_p256.to_string(),
            ),
            (Some("/app"), Some(""), no_p256, no_p256.to_string()),
            // A directory that OpenShell takes as no workspace.
            (
                Some("/proc/1"),
                Some(fixture.spki.as_str()),
                no_workspace,
                "OCI WorkingDir '/proc/1' conflicts with OCI runtime mount '/proc'".to_string(),
            ),
        ] {
            let start = fixture.start("g1");
            assert_eq!(
                fixture.ask_with(workdir, tls_spki).await,
                refused(StatusCode::CONFLICT, answer)
            );
            assert_eq!(failed(), format!("the sandbox container: {report}"));
            assert!(!start.taken());
            assert_eq!(fixture.registry.launch("alice"), None);
        }

        // Each start has the directory of the first one.
        let start = fixture.start("g2");
        fixture.ask().await.unwrap();
        drop(start);
        let _start = fixture.start("g3");
        assert_eq!(
            fixture.ask_with(Some("/srv"), Some(&fixture.spki)).await,
            refused(StatusCode::CONFLICT, no_workspace)
        );
        assert_eq!(
            failed(),
            "the sandbox container: the working directory '/srv' is not the one of the first start"
        );
    }

    #[tokio::test]
    async fn a_key_that_the_driver_could_not_check_is_no_report_and_the_start_goes_on() {
        let fixture = fixture().await;
        let mut notices = fixture.notices.subscribe();
        let start = fixture.start("g1");
        let unchecked = leaf::KeyError::Unchecked;
        let (status, _) = fixture.endpoint.key_error("alice", "u1", unchecked);
        assert_eq!(status, 503);
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert!(notices.try_recv().is_err());
        // The agent asks again, and gets the manifest of the same start.
        fixture.ask().await.unwrap();
        assert!(start.taken());
    }

    #[tokio::test]
    async fn a_question_waits_for_the_launch_of_its_boot_which_goes_on_without_it() {
        let fixture = fixture().await;
        // The keys of the IdP are there after it: the clock stops then.
        fixture.ask().await.unwrap_err();
        tokio::time::pause();
        let _start = fixture.start("g1");
        // The pool takes longer for the launch than a question waits.
        let delay = HOLD + Duration::from_secs(2);
        let placement = &fixture.pooled.placement;
        placement
            .delay_ms
            .store(delay.as_millis() as u64, Ordering::Relaxed);

        let began = tokio::time::Instant::now();
        // The agent ends its first request.
        let first = tokio::time::timeout(Duration::from_secs(1), fixture.ask()).await;
        assert!(first.is_err(), "{first:?}");
        assert_eq!(
            fixture.ask().await,
            refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "the launch of this boot is under way"
            )
        );
        // The clock of the test moves by the millisecond.
        let seconds = || began.elapsed().as_secs();
        assert_eq!(seconds(), (Duration::from_secs(1) + HOLD).as_secs());
        // The launch of the first question went on.
        let manifest = fixture.ask().await.unwrap();
        assert_eq!(seconds(), delay.as_secs());
        let record = fixture.registry.launch("alice").unwrap();
        assert_eq!(record.state, LaunchState::Launched);
        assert_eq!(record.generation, manifest.generation);
        let controller = fixture.pooled.supervision.controller();
        assert_eq!(controller.assignments().len(), 1);
    }

    #[tokio::test]
    async fn a_question_with_no_boot_of_a_start_gets_nothing() {
        let fixture = fixture().await;
        let no_start = refused(StatusCode::NOT_FOUND, "no start of the actor is under way");
        assert_eq!(fixture.ask().await, no_start);
        // A start that did not end the boot before its own yet.
        let launch = launch_of("alice", "g1");
        let start = fixture.tickets.put("alice", "u1", launch, || true).unwrap();
        assert_eq!(fixture.ask().await, no_start);
        // A start that ended.
        start.arm();
        drop(start);
        assert_eq!(fixture.ask().await, no_start);
        assert_eq!(fixture.registry.launch("alice"), None);
    }

    #[tokio::test]
    async fn a_launch_that_the_pool_does_not_take_is_the_report_of_the_start() {
        let fixture = fixture().await;
        let mut notices = fixture.notices.subscribe();
        let start = fixture.start("g1");
        let placement = &fixture.pooled.placement;
        *placement.refuse.lock().unwrap() = Some("no member has room".to_string());
        // The agent ends the wakeup at a 409.
        let over = refused(StatusCode::CONFLICT, tickets::NO_CHILD);
        assert_eq!(fixture.ask().await, over);
        let text = "the supervisor pool did not take the sandbox: no member has room";
        assert_eq!(fixture.tickets.failed("alice", "u1").unwrap(), text);
        assert!(!start.taken());
        let Ok(Notice::Platform(of)) = notices.try_recv() else {
            panic!("a platform event");
        };
        let event = of.event.unwrap();
        assert_eq!(
            [&of.sandbox_id, &event.reason, &event.message],
            ["alice", "NoChild", text]
        );
        // One start is one launch.
        assert_eq!(fixture.ask().await, over);
        let record = fixture.registry.launch("alice").unwrap();
        assert_eq!(record.state, LaunchState::Retired);
        assert!(fixture.pooled.withdrawn(&record.route));
    }

    #[tokio::test]
    async fn a_launch_with_no_manifest_is_the_report_of_each_question_until_the_registry_has_it() {
        let fixture = fixture().await;
        let mut notices = fixture.notices.subscribe();
        let start = fixture.start("g1");
        let placement = &fixture.pooled.placement;
        *placement.refuse.lock().unwrap() = Some("no member has room".to_string());
        // The registry has the launch, and writes no record of alice from
        // then on.
        let blocked = fixture._dir.path().join("alice.json.tmp");
        *placement.hook.lock().unwrap() = Some(Box::new({
            let blocked = blocked.clone();
            move || std::fs::create_dir(&blocked).unwrap()
        }));
        let unkept = refused(StatusCode::SERVICE_UNAVAILABLE, UNKEPT.1);
        assert_eq!(fixture.ask().await, unkept);
        assert_eq!(fixture.ask().await, unkept);
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert_eq!(fixture.cause(), None);
        assert!(notices.try_recv().is_err());

        // The same question keeps the cause of that launch. The pool, which
        // refuses one launch only, gets no other one.
        std::fs::remove_dir(&blocked).unwrap();
        let over = refused(StatusCode::CONFLICT, tickets::NO_CHILD);
        assert_eq!(fixture.ask().await, over);
        let text = "the supervisor pool did not take the sandbox: no member has room";
        assert_eq!(fixture.tickets.failed("alice", "u1").unwrap(), text);
        assert_eq!(fixture.cause().unwrap(), text);
        assert!(matches!(notices.try_recv(), Ok(Notice::Platform(_))));
        assert!(!start.taken());
        let record = fixture.registry.launch("alice").unwrap();
        assert_eq!(record.state, LaunchState::Retired);
        assert!(fixture.pooled.withdrawn(&record.route));
        assert_eq!(fixture.ask().await, over);
    }

    /// The pool has the launch of the boot of a start of `alice`. The clock
    /// of the test stands from then on. The result of that launch comes to
    /// the receiver.
    async fn a_start_whose_launch_is_held(
        fixture: &Fixture,
    ) -> (Start<'_>, watch::Receiver<Outcome>) {
        // The keys of the IdP are there after it: the clock stops then.
        fixture.ask().await.unwrap_err();
        tokio::time::pause();
        let delay = &fixture.pooled.placement.delay_ms;
        delay.store(10_000, Ordering::Relaxed);
        let start = fixture.start("g1");
        let first = tokio::time::timeout(Duration::from_secs(1), fixture.ask()).await;
        assert!(first.is_err(), "{first:?}");
        delay.store(0, Ordering::Relaxed);
        let asked = fixture
            .tickets
            .ask("alice", "u1", "/app", &fixture.spki, || Ok(()));
        let Answer::Known { outcome, .. } = asked else {
            panic!("{asked:?}");
        };
        (start, outcome)
    }

    /// A start of `alice` ends while the pool has the launch of its boot.
    /// The result of that launch comes to what this returns.
    async fn a_start_that_ends_before_its_launch(fixture: &Fixture) -> watch::Receiver<Outcome> {
        let (start, outcome) = a_start_whose_launch_is_held(fixture).await;
        drop(start);
        outcome
    }

    /// The launch of `a_start_whose_launch_is_held` came back with no
    /// manifest: its task ended.
    async fn came_back(mut outcome: watch::Receiver<Outcome>) {
        let result = outcome.wait_for(Option::is_some);
        let result = tokio::time::timeout(Duration::from_secs(60), result).await;
        let result = result.expect("the launch came back").unwrap();
        assert!(matches!(*result, Some(Err(_))), "{result:?}");
    }

    #[tokio::test]
    async fn a_launch_that_comes_back_after_the_end_of_its_start_gets_no_manifest() {
        let fixture = fixture().await;
        let (start, launch) = a_start_whose_launch_is_held(&fixture).await;
        // The resume answered, and the launch of the start has no manifest.
        let end = start.end(|_| panic!("the launch has no manifest"));
        assert_eq!(end, tickets::End::NotTaken);

        // The start is there still.
        came_back(launch).await;
        let record = fixture.registry.launch("alice").unwrap();
        assert_eq!(record.state, LaunchState::Retired);
        assert!(fixture.pooled.withdrawn(&record.route));
        drop(start);
    }

    #[tokio::test]
    async fn a_question_that_waits_for_a_launch_whose_start_ended_asks_again() {
        let fixture = fixture().await;
        let mut notices = fixture.notices.subscribe();
        // The keys of the IdP are there after it: the clock stops then.
        fixture.ask().await.unwrap_err();
        tokio::time::pause();
        let delay = &fixture.pooled.placement.delay_ms;
        delay.store(2_000, Ordering::Relaxed);
        let start = fixture.start("g1");
        // The question waits for the launch, and the start ends.
        let ask = fixture.ask();
        tokio::pin!(ask);
        let held = tokio::time::timeout(Duration::from_secs(1), &mut ask).await;
        assert!(held.is_err(), "{held:?}");
        drop(start);
        // No 409: the agent would ask no more, and its probe would pass
        // with no child.
        let no_start = refused(StatusCode::NOT_FOUND, "no start of the actor is under way");
        assert_eq!(ask.await, no_start);
        assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        assert!(notices.try_recv().is_err());

        // The next start of the actor.
        delay.store(0, Ordering::Relaxed);
        let later = fixture.start("g2");
        fixture.ask().await.unwrap();
        assert!(later.taken());
    }

    #[tokio::test]
    async fn a_launch_that_comes_back_after_its_start_is_no_report_of_a_later_start() {
        // A later start of the actor is under way still, or it ended and
        // its sandbox runs.
        for under_way in [true, false] {
            let fixture = fixture().await;
            let mut notices = fixture.notices.subscribe();
            let first = a_start_that_ends_before_its_launch(&fixture).await;
            let start = fixture.start("g2");
            fixture.ask().await.unwrap();
            let start = under_way.then_some(start);
            let live = fixture.registry.launch("alice");

            came_back(first).await;
            assert_eq!(fixture.tickets.failed("alice", "u1"), None, "{under_way}");
            assert!(notices.try_recv().is_err(), "{under_way}");
            assert_eq!(fixture.registry.launch("alice"), live, "{under_way}");
            assert_eq!(start.is_some_and(|start| start.taken()), under_way);
            tokio::time::resume();
        }
    }

    #[tokio::test]
    async fn a_launch_that_comes_back_after_a_delete_makes_no_entry_and_no_event() {
        let fixture = fixture().await;
        let mut notices = fixture.notices.subscribe();
        let launch = a_start_that_ends_before_its_launch(&fixture).await;
        // The delete of the sandbox.
        fixture.pooled.launches.retire("alice", "delete");
        fixture.tickets.forget("alice");
        fixture.registry.remove("alice").unwrap();

        came_back(launch).await;
        assert!(notices.try_recv().is_err());
        // The tickets have no entry of the name: a later actor of it is
        // no other actor.
        let answer = fixture
            .tickets
            .ask("alice", "u2", "/app", &fixture.spki, || Ok(()));
        assert!(matches!(answer, Answer::NoTicket), "{answer:?}");
    }

    #[tokio::test]
    async fn a_report_is_why_the_container_has_no_child() {
        let fixture = fixture().await;
        let failed = || fixture.tickets.failed("alice", "u1");
        let mut notices = fixture.notices.subscribe();
        let start = fixture.start("g1");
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
        // A question of the start gets no manifest.
        assert_eq!(
            fixture.ask().await,
            refused(StatusCode::CONFLICT, tickets::NO_CHILD)
        );
        drop(start);

        let start = fixture.start("g2");
        assert_eq!(fixture.report(&"x".repeat(2000)).await, StatusCode::OK);
        assert_eq!(failed().unwrap().chars().count(), TEXT_LIMIT);
        drop(start);

        // A box of an agent that holds no request of this version: here
        // a reply.
        let _start = fixture.start("g3");
        let token = fixture.idp.token(&claims());
        let sandbox = container_key(&fixture.key);
        let no_request = manifest("g1", "sandbox").seal("u1", &fixture.key.public(), &sandbox);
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
    async fn a_question_of_no_start_keeps_no_directory_and_is_no_report() {
        let fixture = fixture().await;
        let mut notices = fixture.notices.subscribe();
        let no_start = refused(StatusCode::NOT_FOUND, "no start of the actor is under way");
        let token = fixture.idp.token(&claims());
        let driver = fixture.key.public();
        let no_request = || {
            let sandbox = container_key(&fixture.key);
            manifest("g1", "sandbox").seal("u1", &driver, &sandbox)
        };
        // No start, and a start that did not end the boot before its own
        // yet.
        for under_way in [false, true] {
            let launch = launch_of("alice", "g1");
            let put = || fixture.tickets.put("alice", "u1", launch, || true);
            let _start = under_way.then(|| put().unwrap());
            for (workdir, tls_spki) in [
                (Some("/app"), Some(fixture.spki.as_str())),
                // The questions that the driver refuses by itself.
                (None, Some(fixture.spki.as_str())),
                (Some("/app"), Some("")),
                (Some("/proc/1"), Some(fixture.spki.as_str())),
            ] {
                assert_eq!(fixture.ask_with(workdir, tls_spki).await, no_start);
            }
            assert_eq!(
                fixture.post(Some(&token), no_request()).await.0,
                StatusCode::BAD_REQUEST
            );
            assert_eq!(fixture.tickets.failed("alice", "u1"), None);
        }
        assert!(notices.try_recv().is_err());

        // The sandbox has no directory yet: the first question of a start
        // names it.
        let start = fixture.start("g2");
        let asked = fixture.ask_with(Some("/srv"), Some(&fixture.spki)).await;
        asked.unwrap();
        assert!(start.taken());
        assert_eq!(fixture.registry.launch("alice").unwrap().workdir, "/srv");
    }

    #[tokio::test]
    async fn a_question_that_a_start_refused_is_no_report_of_the_next_start() {
        // The driver did not keep the directory of the question, or the
        // first question of the boot named another one.
        for keep in [Err("no directory".to_string()), Ok(())] {
            let fixture = fixture().await;
            let mut notices = fixture.notices.subscribe();
            let start = fixture.start("g1");
            if keep.is_ok() {
                fixture.ask().await.unwrap();
            }
            let tickets = &fixture.tickets;
            let (of, why) = match tickets.ask("alice", "u1", "/srv", &fixture.spki, || keep) {
                Answer::NoWorkdir(of, why) => (of, why),
                Answer::OtherQuestion(of) => (of, tickets::OTHER_QUESTION.to_string()),
                other => panic!("{other:?}"),
            };
            // The start ends, and the next one begins, before the endpoint
            // gives the refusal to the tickets.
            drop(start);
            let later = fixture.start("g2");
            let endpoint = &fixture.endpoint;
            let refusal = endpoint.refuse("alice", "u1", Some(&of), &why, NO_WORKSPACE);
            assert_eq!(refusal, NO_START);
            assert_eq!(tickets.failed("alice", "u1"), None);
            assert!(notices.try_recv().is_err());
            fixture.ask().await.unwrap();
            assert!(later.taken());
        }
    }

    /// The agent says a report again after 30 s when it got a 200 or a 4xx,
    /// and after 1 s when it got another answer. Its wakeup probe gets a
    /// 200 after a 200 here only (`agent/src/run/tests.rs`).
    #[tokio::test]
    async fn a_report_with_no_generation_is_of_a_start_before_its_first_question_only() {
        let fixture = fixture().await;
        let mut notices = fixture.notices.subscribe();
        let failed = || fixture.tickets.failed("alice", "u1");
        // No start.
        assert_eq!(fixture.report("not root").await, StatusCode::NOT_FOUND);
        // A start that did not end the boot before its own yet.
        let launch = launch_of("alice", "g1");
        let start = fixture.tickets.put("alice", "u1", launch, || true).unwrap();
        assert_eq!(fixture.report("not root").await, StatusCode::NOT_FOUND);
        // A start whose boot asked.
        start.arm();
        fixture.ask().await.unwrap();
        assert_eq!(fixture.report("not root").await, StatusCode::NOT_FOUND);
        assert!(start.taken());
        // A sandbox that runs.
        drop(start);
        assert_eq!(fixture.report("not root").await, StatusCode::NOT_FOUND);
        assert_eq!(failed(), None);
        assert!(notices.try_recv().is_err());

        let _start = fixture.start("g2");
        assert_eq!(fixture.report("not root").await, StatusCode::OK);
        assert_eq!(failed().unwrap(), "the sandbox container: not root");
        assert!(matches!(notices.try_recv(), Ok(Notice::Platform(_))));
    }

    #[tokio::test]
    async fn a_report_of_a_generation_is_of_the_start_of_that_launch_or_of_the_boot_that_runs() {
        let fixture = fixture().await;
        let mut notices = fixture.notices.subscribe();
        let failed = || fixture.cause();
        let ended = "the sandbox container: the child ended";
        let (ok, no_boot) = (StatusCode::OK, StatusCode::NOT_FOUND);

        // A start is under way: a report names the generation of its
        // launch, which is not the one of the gateway.
        let start = fixture.start("g1");
        let first = fixture.ask().await.unwrap().generation;
        assert_eq!(
            fixture.report_of(Some("g1"), "the child ended").await,
            no_boot
        );
        assert_eq!(failed(), None);
        assert!(notices.try_recv().is_err());
        let about = Some(first.as_str());
        assert_eq!(fixture.report_of(about, "the child ended").await, ok);
        assert_eq!(fixture.report_of(about, "a later text").await, ok);
        assert_eq!(failed().unwrap(), ended);
        assert!(matches!(notices.try_recv(), Ok(Notice::Platform(_))));
        // The start ended, the revert of its actor failed, and the agent
        // says it again: the driver has that report.
        drop(start);
        fixture.pooled.launches.retire("alice", "the start failed");
        assert_eq!(fixture.report_of(about, "a later text").await, ok);
        assert_eq!(failed().unwrap(), ended);
        assert!(notices.try_recv().is_err());

        // The next start has no report, and its sandbox runs.
        let start = fixture.start("g2");
        let second = fixture.ask().await.unwrap().generation;
        drop(start);
        assert_eq!(failed(), None);
        let runs = Some(second.as_str());
        // A later start did not end that boot yet. Only the start says
        // which report it has, and the launch that runs does not.
        let launch = launch_of("alice", "g3");
        let later = fixture.tickets.put("alice", "u1", launch, || true).unwrap();
        assert_eq!(
            fixture.report_of(runs, "the child ended").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(later);
        // No start is under way: the boot that runs has the report.
        assert_eq!(fixture.report_of(about, "the child ended").await, no_boot);
        assert_eq!(failed(), None);
        assert!(notices.try_recv().is_err());
        assert_eq!(fixture.report_of(runs, "the child ended").await, ok);
        assert_eq!(fixture.report_of(runs, "a later text").await, ok);
        assert_eq!(failed().unwrap(), ended);
        assert!(matches!(notices.try_recv(), Ok(Notice::Platform(_))));
        assert!(notices.try_recv().is_err());

        // A driver that started again holds nothing for the actor: the
        // registry knows the report.
        fixture.tickets.forget("alice");
        assert_eq!(fixture.report_of(runs, "a later text").await, ok);
        assert_eq!(failed().unwrap(), ended);
        assert!(notices.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_report_that_the_registry_does_not_write_gets_a_503_and_comes_again() {
        /// The agent reports for the generation `about`. With none, it
        /// asks with no working directory, which is a report of the start.
        async fn says(fixture: &Fixture, about: Option<&str>) -> StatusCode {
            if about.is_some() {
                return fixture.report_of(about, "the child ended").await;
            }
            let answered = fixture.ask_with(None, Some(&fixture.spki)).await;
            answered.unwrap_err().0
        }
        for question in [false, true] {
            let fixture = fixture().await;
            let mut notices = fixture.notices.subscribe();
            let _start = fixture.start("g1");
            // A question is a report only before the manifest of the boot.
            let generation = match question {
                true => None,
                false => Some(fixture.ask().await.unwrap().generation),
            };
            let about = generation.as_deref();
            let record = fixture.registry.launch("alice");
            // The registry writes no record of alice.
            let blocked = fixture._dir.path().join("alice.json.tmp");
            std::fs::create_dir(&blocked).unwrap();
            assert_eq!(says(&fixture, about).await, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(fixture.tickets.failed("alice", "u1"), None);
            assert_eq!(fixture.cause(), None);
            assert_eq!(fixture.registry.launch("alice"), record);
            assert!(notices.try_recv().is_err());

            // The start has no report: its agent gets the manifest still,
            // and the driver keeps the report that comes again.
            std::fs::remove_dir(&blocked).unwrap();
            if !question {
                assert!(fixture.ask().await.is_ok());
            }
            let kept = match question {
                true => StatusCode::CONFLICT,
                false => StatusCode::OK,
            };
            assert_eq!(says(&fixture, about).await, kept);
            assert!(fixture.cause().is_some());
            assert!(matches!(notices.try_recv(), Ok(Notice::Platform(_))));
        }
    }

    #[tokio::test]
    async fn a_report_during_a_stop_of_its_boot_is_kept_when_the_boot_runs_after_the_stop() {
        for runs_after in [true, false] {
            let fixture = fixture().await;
            let mut notices = fixture.notices.subscribe();
            let failed = || fixture.cause();
            let start = fixture.start("g1");
            let generation = fixture.ask().await.unwrap().generation;
            drop(start);
            let about = Some(generation.as_str());
            fixture.pooled.bind("alice", "x1");

            let stop = fixture.pooled.launches.stop("alice", "u1");
            assert_eq!(fixture.pooled.state("alice"), LaunchState::Stopping);
            // The driver keeps nothing, and the agent says it again soon.
            assert_eq!(
                fixture.report_of(about, "the child ended").await,
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(failed(), None);
            assert!(notices.try_recv().is_err());

            if runs_after {
                // The suspend failed, and the actor runs the same boot.
                let runs = running("alice", "u1", "x1");
                stop.failed(Ok(&runs), "the suspend failed");
                assert_eq!(
                    fixture.report_of(about, "the child ended").await,
                    StatusCode::OK
                );
                assert_eq!(failed().unwrap(), "the sandbox container: the child ended");
                assert!(matches!(notices.try_recv(), Ok(Notice::Platform(_))));
            } else {
                stop.stopped("stop");
                assert_eq!(
                    fixture.report_of(about, "the child ended").await,
                    StatusCode::NOT_FOUND
                );
                assert_eq!(failed(), None);
                assert!(notices.try_recv().is_err());
            }
        }
    }

    #[tokio::test]
    async fn a_report_of_the_boot_that_a_start_did_not_end_yet_comes_again() {
        for suspend_fails in [true, false] {
            let fixture = fixture().await;
            let mut notices = fixture.notices.subscribe();
            let failed = || fixture.cause();
            let start = fixture.start("g1");
            let generation = fixture.ask().await.unwrap().generation;
            drop(start);
            let report = || fixture.report_of(Some(&generation), "the child ended");
            fixture.pooled.bind("alice", "x1");

            // The next start has its ticket, and then stops the boot that
            // runs. The driver keeps nothing, and the agent says it again
            // soon.
            let launch = launch_of("alice", "g2");
            let later = fixture.tickets.put("alice", "u1", launch, || true).unwrap();
            assert_eq!(report().await, StatusCode::SERVICE_UNAVAILABLE);
            let stop = fixture.pooled.launches.stop("alice", "u1");
            assert_eq!(report().await, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(failed(), None);
            assert!(notices.try_recv().is_err());

            if suspend_fails {
                // The start failed, and the actor runs as before it.
                let runs = running("alice", "u1", "x1");
                stop.failed(Ok(&runs), "the suspend failed");
                drop(later);
                assert_eq!(report().await, StatusCode::OK);
                assert_eq!(failed().unwrap(), "the sandbox container: the child ended");
                assert!(matches!(notices.try_recv(), Ok(Notice::Platform(_))));
            } else {
                // The boot is over, and the start goes on to its own.
                stop.stopped("a new start");
                later.arm();
                assert_eq!(report().await, StatusCode::NOT_FOUND);
                assert_eq!(failed(), None);
                fixture.ask().await.unwrap();
                assert!(later.taken());
            }
            assert!(notices.try_recv().is_err());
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
    pub(crate) struct Log(pub(crate) Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What this thread logs from `level` on, until the drop of the second
    /// value.
    pub(crate) fn log_from(level: tracing::Level) -> (Log, impl Sized) {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(level)
            .with_writer(move || writer.clone())
            .finish();
        // With two subscribers in the process, tracing asks each of them
        // about a log line, and not only the one of the thread that is first.
        let other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        (log, (other, tracing::subscriber::set_default(subscriber)))
    }

    #[tokio::test]
    async fn what_an_agent_says_again_each_second_is_no_warning() {
        let fixture = fixture().await;
        let start = fixture.start("g1");
        let generation = fixture.ask().await.unwrap().generation;
        drop(start);
        let (log, _guard) = log_from(tracing::Level::DEBUG);

        // A report during a stop of its boot.
        let _stop = fixture.pooled.launches.stop("alice", "u1");
        let report = fixture.report_of(Some(&generation), "ended in a stop");
        assert_eq!(report.await, StatusCode::SERVICE_UNAVAILABLE);
        // A question that the driver refuses by itself, with no start.
        let question = fixture.ask_with(None, Some(&fixture.spki));
        question.await.unwrap_err();
        // A report of no boot comes again after 30 s.
        let report = fixture.report_of(Some("g9"), "ended before");
        assert_eq!(report.await, StatusCode::NOT_FOUND);

        // The level of the line with the text of each of them.
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let level_of = |text: &str| {
            let line = log.lines().find(|line| line.contains(text));
            line.and_then(|line| line.split_whitespace().nth(1))
        };
        assert_eq!(level_of("ended in a stop"), Some("DEBUG"), "{log}");
        assert_eq!(level_of(NO_KEY), Some("DEBUG"), "{log}");
        assert_eq!(level_of("ended before"), Some("WARN"), "{log}");
        assert_eq!(log.matches(" WARN ").count(), 1, "{log}");
    }

    #[tokio::test]
    async fn a_refused_token_writes_one_line_of_the_log() {
        let fixture = fixture().await;
        let (log, _guard) = log_from(tracing::Level::INFO);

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
    pub(crate) fn certificate(name: &str) -> (String, String) {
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
    async fn the_port_of_a_listener_that_is_gone_is_free() {
        let (certificate, key) = certificate("driver.test");
        let tls = tls(certificate.as_bytes(), key.as_bytes(), "driver.test").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let listener = Listener::new(listener, tls).unwrap();
        let bind = || std::net::TcpListener::bind(address);
        // The task of the listener has the port.
        assert!(bind().is_err());

        drop(listener);
        // The accept task has the socket until it ends: try again.
        let free = async {
            while let Err(err) = bind() {
                assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse, "{err}");
                tokio::task::yield_now().await;
            }
        };
        let free = tokio::time::timeout(HANDSHAKE / 2, free).await;
        free.expect("the port of the listener is free");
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

    /// The agent binary of `agent/`. It is in the process group of the
    /// test: a signal to the group ends it too.
    struct Agent {
        process: Child,
        /// Where its wakeup probe asks.
        probe_port: u16,
    }

    impl Agent {
        /// `dir` has the files that Substrate writes for the actor:
        /// `actor-uid` and `egress-ca.pem`, the CA of its egress.
        fn start(endpoint: u16, driver: &SecretKey, dir: &Path) -> Self {
            let target = concat!(env!("CARGO_MANIFEST_DIR"), "/agent/target");
            let built = Command::new(env!("CARGO"))
                .args(["build", "--quiet", "--locked", "--manifest-path"])
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/agent/Cargo.toml"))
                .args(["--target-dir", target])
                .status()
                .unwrap();
            assert!(built.success(), "the agent builds");
            // After the build: the port is free now, and nothing keeps it.
            // When another process takes it before the agent listens, the
            // agent ends and the test fails. The port is below the ones that
            // the kernel gives to a socket that names none, and the search
            // begins at a port of this process, so that is seldom.
            let first = 20000 + u16::try_from(std::process::id() % 10000).unwrap();
            let probe_port = (first..32768)
                .find(|port| std::net::TcpListener::bind(("0.0.0.0", *port)).is_ok())
                .unwrap();
            let process = Command::new(format!("{target}/debug/openshell-substrate-agent"))
                .args(["--endpoint", &format!("127.0.0.1:{endpoint}")])
                .args(["--driver-key", &driver.public().to_string()])
                .arg("--actor-uid-file")
                .arg(dir.join("actor-uid"))
                .arg("--egress-ca-file")
                .arg(dir.join("egress-ca.pem"))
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
                .env(wire::KEY_ENV, container_key(driver).hex())
                .spawn()
                .unwrap();
            Self {
                process,
                probe_port,
            }
        }
    }

    impl Drop for Agent {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let begin = Instant::now();
        while !done() {
            assert!(begin.elapsed() < Duration::from_secs(30), "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The status that the wakeup probe of the agent on `port` gets.
    /// Nothing when no status comes in 5 s: the agent does not listen, or
    /// it sends no status line of 64 bytes at most.
    fn probe(port: u16) -> Option<u16> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let left = || {
            Some(deadline.saturating_duration_since(Instant::now())).filter(|left| !left.is_zero())
        };
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = std::net::TcpStream::connect_timeout(&address, left()?).ok()?;
        stream.set_write_timeout(Some(left()?)).ok()?;
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: probe\r\n\r\n")
            .ok()?;
        // The status line only: a peer can send without an end.
        let mut head = [0; 64];
        let mut read = 0;
        while !head[..read].contains(&b'\n') {
            stream.set_read_timeout(Some(left()?)).ok()?;
            match std::io::Read::read(&mut stream, &mut head[read..]).ok()? {
                0 => return None,
                count => read += count,
            }
        }
        let head = std::str::from_utf8(&head[..read]).ok()?;
        head.split(' ').nth(1)?.parse().ok()
    }

    /// The two halves of a report, each of them the real one. A layer puts
    /// the token of the actor on each request, as Substrate's egress does,
    /// and the agent takes the driver's certificate for the one of the
    /// egress. The agent must start as root: it drops to the identity of
    /// the workload, and starts its child then. The process of a test is
    /// not root, so its agent reports that and asks for nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_agent_binary_reports_to_the_endpoint_that_it_is_not_root() {
        // SAFETY: geteuid reads one value of the process.
        let euid = unsafe { libc::geteuid() };
        assert_ne!(euid, 0, "run the tests as another user than root");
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
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("egress-ca.pem"), certificate).unwrap();
        std::fs::write(dir.path().join("actor-uid"), "u1").unwrap();

        let _start = fixture.start("g1");
        let agent = Agent::start(port, &fixture.key, dir.path());
        let failed = || fixture.tickets.failed("alice", "u1");
        until("the agent reports", || failed().is_some());
        assert_eq!(
            failed().unwrap(),
            format!(
                "the sandbox container: the container starts as uid {euid}: Substrate did not apply the template's run_as_user"
            )
        );
        // The agent has the answer to its report: the wakeup can end.
        until("the probe gets 200", || {
            probe(agent.probe_port) == Some(200)
        });
        // The agent asked for nothing: no launch began.
        assert_eq!(fixture.registry.launch("alice"), None);
    }
}
