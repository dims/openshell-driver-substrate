// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The listener. For each connection: the outer TLS with a client
//! certificate, the routing preface, the driver's admission, the dial of
//! the owner member, the reply, and then the bytes both ways until one side
//! closes or the driver's terms close the pair.

use std::fmt::Display;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, sleep_until, timeout, timeout_at};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::server::TlsStream;

use crate::api::{Admit, Api, Grant};
use crate::log::{Line, Log};
use crate::preface::{self, Reply};
#[cfg(feature = "test-control")]
use crate::table::Kept;
use crate::table::{By, Table};

/// The dials of members for one client connection: the owner that the
/// driver names, and the one that a redirect and the driver both name.
const MAX_DIALS: usize = 2;
/// Bound on the write of a refusal and on the close of a client.
const CLOSE_GRACE: Duration = Duration::from_millis(250);
/// How long a shutdown waits for the connections to end.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// The limit of one call for the terms.
const TERMS_LIMIT: Duration = Duration::from_secs(2);

type Client = TlsStream<TcpStream>;

pub struct Config {
    /// The runtime port of the members. No other port is dialed.
    pub member_port: u16,
    /// From the end of the TLS handshake to the reply at the client. The
    /// runtime gives a hop 2 s.
    pub open_deadline: Duration,
    pub handshake_timeout: Duration,
    /// The time between two calls for the terms.
    pub terms_interval: Duration,
    /// After one side of a pair ended, the other side ends in this time.
    /// The relay of an actor has the same time.
    pub drain: Duration,
    /// Connections in the TLS handshake.
    pub max_handshakes: usize,
    /// Connections from the end of the handshake to the reply, in total and
    /// for one client certificate.
    pub max_opens: usize,
    pub max_opens_per_leaf: usize,
    /// The address of the port that says ready. An open port means that the
    /// front reached the driver's API one time since its start, and nothing
    /// more: it opens at the first answer to a call for the terms and stays
    /// open until the front ends. A connection to it gets the close and no
    /// line of the log. With no address the front has no such port.
    pub ready_listen: Option<SocketAddr>,
    /// A control for a test on a cluster. The pairs of a route stay open
    /// when the driver names a greater epoch for it, and the log has a
    /// `would_close` line for each one.
    #[cfg(feature = "test-control")]
    pub keep_older_pairs: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            member_port: 5500,
            open_deadline: Duration::from_millis(1500),
            handshake_timeout: Duration::from_secs(5),
            terms_interval: Duration::from_secs(2),
            drain: Duration::from_secs(5),
            max_handshakes: 256,
            max_opens: 64,
            max_opens_per_leaf: 4,
            ready_listen: None,
            #[cfg(feature = "test-control")]
            keep_older_pairs: false,
        }
    }
}

pub struct Front {
    config: Config,
    acceptor: TlsAcceptor,
    api: Api,
    log: Log,
    table: Mutex<Table>,
    handshakes: Arc<Semaphore>,
    opens: Arc<Semaphore>,
    /// The driver answered a call for the terms.
    reached: Notify,
}

/// The front stopped and it was not the shutdown: the task that asks for
/// the terms ended, or the port that says ready did not open. The log has
/// the line.
#[derive(Debug)]
pub struct Fatal;

/// Why a connection got no pair.
enum Refused {
    BadPreface(io::Error),
    /// The opens in progress of the front (`total`) or of the client
    /// certificate (`leaf`) have no place.
    Limit(&'static str),
    Admit403(String),
    AdmitError,
    Deadline,
    MemberPort,
    DialError,
    MemberUnknown,
    MemberError,
    RedirectDenied,
    /// The table did not take the pair or closed it before the reply: the
    /// route is gone, the driver named a greater epoch, or the front stops.
    Closed(By),
    /// The client did not take the reply.
    ClientError(io::Error),
}

impl Refused {
    fn reason(&self) -> String {
        let reason = match self {
            Self::BadPreface(_) => "bad_preface",
            Self::Limit(_) => "limit",
            Self::Admit403(reason) => return format!("admit_403:{reason}"),
            Self::AdmitError => "admit_error",
            Self::Deadline => "deadline",
            Self::MemberPort => "member_port",
            Self::DialError => "dial_error",
            Self::MemberUnknown => "member_unknown",
            Self::MemberError => "member_error",
            Self::RedirectDenied => "redirect_denied",
            Self::Closed(by) => by.as_str(),
            Self::ClientError(_) => "client_error",
        };
        reason.to_string()
    }
}

/// What the log lines of one connection share.
struct Conn {
    log: Log,
    id: u64,
    /// SHA-256 over the DER of the client's leaf, in hex.
    leaf: String,
    route: Option<String>,
    version: Option<u8>,
    /// The end of the TLS handshake: the start of the open.
    accepted: Instant,
    /// The step in progress, for a refusal by the deadline.
    step: &'static str,
}

impl Conn {
    fn line(&self, event: &str) -> Line {
        let line = self.log.line(event);
        let line = line.kv("conn", self.id).kv("leaf", &self.leaf[..12]);
        match &self.route {
            Some(route) => line.kv("route", route),
            None => line,
        }
    }

    fn refused(&self, reason: &Refused) {
        let line = self.line("refused").kv("reason", reason.reason());
        let line = match reason {
            Refused::Limit(scope) => line.kv("scope", scope),
            Refused::Deadline => line.kv("step", self.step),
            Refused::BadPreface(cause) | Refused::ClientError(cause) => line.kv("cause", cause),
            _ => line,
        };
        line.kv("ms", ms(self.accepted)).emit();
    }
}

/// An open in progress, from the end of the handshake to the reply: one of
/// `max_opens`, one of `max_opens_per_leaf`, and after the preface one of
/// its route.
struct Opening {
    _permit: OwnedSemaphorePermit,
    _leaf: LeafSlot,
    route: Option<RouteSlot>,
}

struct LeafSlot {
    front: Arc<Front>,
    leaf: String,
}

impl Drop for LeafSlot {
    fn drop(&mut self) {
        self.front.table().end_leaf(&self.leaf);
    }
}

struct RouteSlot {
    front: Arc<Front>,
    route: String,
}

impl Drop for RouteSlot {
    fn drop(&mut self) {
        self.front.table().end(&self.route);
    }
}

/// Takes the pair out of the table when its connection ends.
struct Installed {
    front: Arc<Front>,
    route: String,
    conn: u64,
}

impl Drop for Installed {
    fn drop(&mut self) {
        self.front.table().remove(&self.route, self.conn);
    }
}

/// A member that accepted the route.
struct Upstream {
    member: TcpStream,
    version: u8,
    route: String,
    grant: Grant,
}

/// One `dial` line for each connect to a member, also for a connect that
/// the deadline cuts: a connection with no such line dialed no member.
struct Dial<'a> {
    conn: &'a Conn,
    address: SocketAddr,
    started: Instant,
    result: String,
}

impl Drop for Dial<'_> {
    fn drop(&mut self) {
        let line = self.conn.line("dial").kv("address", self.address);
        line.kv("ms", ms(self.started))
            .kv("result", &self.result)
            .emit();
    }
}

impl Front {
    pub fn new(config: Config, tls: Arc<ServerConfig>, api: Api, log: Log) -> Arc<Self> {
        Arc::new(Self {
            handshakes: Arc::new(Semaphore::new(config.max_handshakes)),
            opens: Arc::new(Semaphore::new(config.max_opens)),
            #[cfg(feature = "test-control")]
            table: Mutex::new(Table::new(config.keep_older_pairs)),
            #[cfg(not(feature = "test-control"))]
            table: Mutex::new(Table::default()),
            config,
            acceptor: TlsAcceptor::from(tls),
            api,
            log,
            reached: Notify::new(),
        })
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Serves `listener` until `shutdown` ends. Then it closes the pairs.
    pub async fn run(
        self: Arc<Self>,
        listener: TcpListener,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), Fatal> {
        let sweeper = self.clone().sweep();
        self.serve(listener, shutdown, sweeper).await
    }

    /// `run` with `sweeper` as the task that asks for the terms. A front
    /// with no such task retires no route, so the end of the task is the
    /// end of the front.
    pub async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        shutdown: impl Future<Output = ()>,
        sweeper: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), Fatal> {
        let mut sweeper = tokio::spawn(sweeper);
        let mut connections = JoinSet::new();
        let mut next = 0_u64;
        // The port that says ready. It opens one time.
        let mut ready = None;
        tokio::pin!(shutdown);
        let ended = loop {
            tokio::select! {
                () = &mut shutdown => break Ok(()),
                _ = &mut sweeper => {
                    self.log.line("fatal").kv("cause", "the sweeper ended").emit();
                    break Err(Fatal);
                }
                () = self.reached.notified(), if ready.is_none() => {
                    if let Some(address) = self.config.ready_listen {
                        match open(address).await {
                            Ok((listener, bound)) => {
                                self.log.line("ready").kv("address", bound).emit();
                                ready = Some(listener);
                            }
                            Err(error) => {
                                let cause = format!("the ready port {address}: {error}");
                                self.log.line("fatal").kv("cause", cause).emit();
                                break Err(Fatal);
                            }
                        }
                    }
                }
                // The close is the answer, with no line of the log. This arm
                // is the only user of the port, so the port has no task that
                // can end before the front. An error can pass, as the one of
                // the listener below.
                accepted = accept(ready.as_ref()) => {
                    if let Err(error) = accepted {
                        let line = self.log.line("accept_failed").kv("port", "ready");
                        line.kv("cause", error).emit();
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
                accepted = listener.accept() => match accepted {
                    Ok((tcp, peer)) => {
                        next += 1;
                        self.log.line("accept").kv("conn", next).kv("peer", peer).emit();
                        match self.handshakes.clone().try_acquire_owned() {
                            Ok(handshake) => {
                                connections.spawn(self.clone().connection(next, tcp, handshake));
                            }
                            // Before the TLS: the close is the refusal.
                            Err(_) => {
                                let line = self.log.line("refused").kv("conn", next);
                                line.kv("reason", "limit").kv("scope", "handshake").emit();
                            }
                        }
                    }
                    Err(error) => {
                        // Too many open files, for example. It can pass.
                        self.log.line("accept_failed").kv("cause", error).emit();
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        };
        drop(listener);
        drop(ready);
        sweeper.abort();
        let pairs = self.table().close_all();
        self.log.line("shutdown").kv("pairs", pairs).emit();
        let done = async { while connections.join_next().await.is_some() {} };
        let _ = timeout(SHUTDOWN_GRACE, done).await;
        ended
    }

    /// One more open in progress for the client certificate `leaf`, or the
    /// name of the limit that has no place for it.
    fn begin(self: &Arc<Self>, leaf: &str) -> Result<Opening, &'static str> {
        if !self
            .table()
            .begin_leaf(leaf, self.config.max_opens_per_leaf)
        {
            return Err("leaf");
        }
        let leaf = LeafSlot {
            front: self.clone(),
            leaf: leaf.to_string(),
        };
        let permit = self.opens.clone().try_acquire_owned();
        Ok(Opening {
            _permit: permit.map_err(|_| "total")?,
            _leaf: leaf,
            route: None,
        })
    }

    async fn connection(self: Arc<Self>, id: u64, tcp: TcpStream, handshake: OwnedSemaphorePermit) {
        let started = Instant::now();
        tune(&tcp);
        let failed = |cause: &dyn Display| {
            let line = self.log.line("tls_failed").kv("conn", id);
            line.kv("cause", cause).kv("ms", ms(started)).emit();
        };
        let accepted = timeout(self.config.handshake_timeout, self.acceptor.accept(tcp)).await;
        // The handshake ended, so its place is free.
        drop(handshake);
        let mut tls = match accepted {
            Ok(Ok(tls)) => tls,
            Ok(Err(error)) => return failed(&error),
            Err(_) => return failed(&"timeout"),
        };
        let Some(leaf) = tls.get_ref().1.peer_certificates().and_then(<[_]>::first) else {
            return failed(&"no client certificate");
        };
        let mut conn = Conn {
            log: self.log.clone(),
            id,
            leaf: format!("{:x}", Sha256::digest(leaf)),
            route: None,
            version: None,
            accepted: Instant::now(),
            step: "preface",
        };
        let deadline = conn.accepted + self.config.open_deadline;
        let mut opening = match self.begin(&conn.leaf) {
            Ok(opening) => opening,
            // No preface was read, so the version is not known: the close
            // is the refusal.
            Err(scope) => return refuse(tls, &conn, &Refused::Limit(scope)).await,
        };
        let negotiated = self.negotiate(&mut tls, &mut conn, &mut opening.route);
        let negotiated = timeout_at(deadline, negotiated).await;
        let upstream = match negotiated.unwrap_or(Err(Refused::Deadline)) {
            Ok(upstream) => upstream,
            Err(reason) => return refuse(tls, &conn, &reason).await,
        };
        // In the table before the splice, so the next sweep covers the pair.
        let installed = self
            .table()
            .install(&upstream.route, id, upstream.grant.epoch);
        let mut closed = match installed {
            Ok(placed) => {
                #[cfg(feature = "test-control")]
                self.would_close("install", &placed.kept);
                placed.closed
            }
            Err(by) => return refuse(tls, &conn, &Refused::Closed(by)).await,
        };
        let _installed = Installed {
            front: self.clone(),
            route: upstream.route.clone(),
            conn: id,
        };
        conn.step = "reply";
        let replied = reply(&mut tls, upstream.version, &mut closed);
        let replied = timeout_at(deadline, replied).await;
        match replied.unwrap_or(Err(Refused::Deadline)) {
            Ok(()) => {}
            // No byte of an accept went out, so the refusal is the reply.
            Err(reason @ Refused::Closed(_)) => return refuse(tls, &conn, &reason).await,
            // The client may have a part of the accept, so no refusal follows.
            Err(reason) => return conn.refused(&reason),
        }
        drop(opening);
        let grant = &upstream.grant;
        conn.line("open")
            .kv("ms", ms(conn.accepted))
            .kv("version", upstream.version)
            .kv("epoch", grant.epoch)
            .kv("owner", &grant.owner)
            .kv("address", &grant.address)
            .emit();
        let opened = Instant::now();
        let end = splice(tls, upstream.member, closed, self.config.drain).await;
        let line = conn
            .line("closed")
            .kv("by", end.by.as_str())
            .kv("seconds", format!("{:.3}", opened.elapsed().as_secs_f64()))
            .kv("to_member", end.to_member)
            .kv("to_client", end.to_client);
        match end.cause {
            Some(cause) => line.kv("cause", cause).emit(),
            None => line.emit(),
        }
    }

    /// From the preface to a member that accepted the route. No member is
    /// dialed before the driver admits the route for the client's leaf.
    async fn negotiate(
        self: &Arc<Self>,
        tls: &mut Client,
        conn: &mut Conn,
        slot: &mut Option<RouteSlot>,
    ) -> Result<Upstream, Refused> {
        let (version, route) = preface::read(tls).await.map_err(Refused::BadPreface)?;
        conn.version = Some(version);
        conn.route = Some(route.clone());
        conn.line("preface").kv("version", version).emit();
        // From here to the end of this open the front asks the driver for
        // the terms of the route, and the table keeps what they say.
        self.table().begin(&route);
        *slot = Some(RouteSlot {
            front: self.clone(),
            route: route.clone(),
        });
        let mut grant = self.admit(conn, &route).await?;
        let mut redirect = None;
        let mut dials = 0;
        loop {
            let address: SocketAddr = grant.address.parse().map_err(|_| Refused::AdmitError)?;
            if address.port() != self.config.member_port {
                return Err(Refused::MemberPort);
            }
            if redirect.is_some_and(|owner| owner != address) {
                return Err(Refused::RedirectDenied);
            }
            dials += 1;
            let mut member = dial(conn, address).await?;
            conn.step = "member_reply";
            // Version 2 also for a version 1 client: the reply says whether
            // this member hosts the route.
            let reply = async {
                let preface = preface::encode(preface::V2, &route);
                member.write_all(&preface).await?;
                preface::read_reply(&mut member).await
            };
            let reply = reply.await;
            let line = conn.line("member_reply");
            match reply {
                Ok(Reply::Accept(named)) => {
                    let line = line.kv("code", "01");
                    match named {
                        Some(named) => line.kv("address", named).emit(),
                        None => line.emit(),
                    }
                    return Ok(Upstream {
                        member,
                        version,
                        route,
                        grant,
                    });
                }
                Ok(Reply::Unknown) => {
                    line.kv("code", "03").emit();
                    return Err(Refused::MemberUnknown);
                }
                Ok(Reply::Redirect(owner)) => {
                    line.kv("code", "02").kv("address", owner).emit();
                    if dials == MAX_DIALS {
                        return Err(Refused::RedirectDenied);
                    }
                    redirect = Some(owner);
                }
                Err(error) => {
                    line.kv("code", "none").kv("cause", error).emit();
                    return Err(Refused::MemberError);
                }
            }
            // The redirect is a hint. The driver names the owner.
            grant = self.admit(conn, &route).await?;
        }
    }

    async fn admit(&self, conn: &mut Conn, route: &str) -> Result<Grant, Refused> {
        conn.step = "admit";
        let started = Instant::now();
        let answer = self.api.admit(route, &conn.leaf).await;
        let line = conn.line("admit");
        match answer {
            Ok(Admit::Granted(grant)) => {
                line.kv("result", 200)
                    .kv("ms", ms(started))
                    .kv("address", &grant.address)
                    .kv("epoch", grant.epoch)
                    .kv("owner", &grant.owner)
                    .emit();
                Ok(grant)
            }
            Ok(Admit::Denied(reason)) => {
                let line = line.kv("result", 403).kv("ms", ms(started));
                line.kv("reason", &reason).emit();
                Err(Refused::Admit403(reason))
            }
            Err(error) => {
                let line = line.kv("result", "error").kv("ms", ms(started));
                line.kv("cause", error).emit();
                Err(Refused::AdmitError)
            }
        }
    }

    /// The evidence of the control `keep_older_pairs`: one line for each
    /// pair that stays open, and that the greater epoch closes when the
    /// control is off. `source` is `sweep` for the epoch of a reply and
    /// `install` for the epoch of a grant.
    #[cfg(feature = "test-control")]
    fn would_close(&self, source: &str, kept: &[Kept]) {
        for pair in kept {
            let line = self.log.line("would_close").kv("source", source);
            let line = line.kv("conn", pair.conn).kv("route", &pair.route);
            line.kv("pair_epoch", pair.pair_epoch)
                .kv("epoch", pair.epoch)
                .emit();
        }
    }

    /// Asks the driver for the terms of the routes in use, one call at a
    /// time. A call that fails closes nothing, however many fail: the pairs
    /// stay through a restart of the driver.
    async fn sweep(self: Arc<Self>) {
        let mut tick = tokio::time::interval(self.config.terms_interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // The driver answered a call of this front.
        let mut reached = false;
        // The calls that failed since the last good one, and the time of
        // that one. Before the first good call it is the start.
        let mut misses = 0_u64;
        let mut good = Instant::now();
        loop {
            tick.tick().await;
            let routes = self.table().in_use();
            // With no route in use there is nothing to ask. Until the first
            // answer the front asks all the same: it shows that the calls
            // work.
            if routes.is_empty() && reached {
                continue;
            }
            let line = self.log.line("terms");
            let called = Instant::now();
            let terms = match timeout(TERMS_LIMIT, self.api.terms(&routes)).await {
                Ok(Ok(terms)) => terms,
                failed => {
                    misses += 1;
                    let line = match failed {
                        Ok(Err(error)) => line.kv("result", "error").kv("cause", error),
                        _ => line.kv("result", "timeout"),
                    };
                    line.kv("misses", misses).kv("stale_ms", ms(good)).emit();
                    continue;
                }
            };
            if !reached {
                reached = true;
                let line = self.log.line("driver_api").kv("result", "ok");
                line.kv("ms", ms(called)).emit();
                self.reached.notify_one();
            }
            let recovered = std::mem::take(&mut misses);
            good = Instant::now();
            let line = line.kv("boot", &terms.boot).kv("revision", terms.revision);
            let swept = self.table().sweep(&terms);
            #[cfg(feature = "test-control")]
            if let Some(swept) = &swept {
                self.would_close("sweep", &swept.kept);
            }
            let line = match swept {
                None => line.kv("result", "stale"),
                Some(swept) if swept.changed || swept.closed > 0 || recovered > 0 => {
                    let line = line.kv("result", "ok").kv("asked", routes.len());
                    line.kv("closed", swept.closed)
                }
                Some(_) => continue,
            };
            match recovered {
                0 => line.emit(),
                misses => line.kv("recovered_after", misses).emit(),
            }
        }
    }
}

fn ms(since: Instant) -> u128 {
    since.elapsed().as_millis()
}

/// The listener of the port that says ready, and the address that it has.
async fn open(address: SocketAddr) -> io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(address).await?;
    let bound = listener.local_addr()?;
    Ok((listener, bound))
}

/// The next connection to the port that says ready. A port that is not open
/// has none.
async fn accept(ready: Option<&TcpListener>) -> io::Result<(TcpStream, SocketAddr)> {
    match ready {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

/// No delay of small writes, and keepalive with the times that a member
/// sets on its side.
fn tune(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
}

async fn dial(conn: &mut Conn, address: SocketAddr) -> Result<TcpStream, Refused> {
    conn.step = "dial";
    let mut dial = Dial {
        conn,
        address,
        started: Instant::now(),
        result: "cancelled".to_string(),
    };
    match TcpStream::connect(address).await {
        Ok(member) => {
            tune(&member);
            dial.result = "ok".to_string();
            Ok(member)
        }
        Err(error) => {
            dial.result = error.to_string();
            Err(Refused::DialError)
        }
    }
}

/// The accept for a client whose pair is in the table: `01 00` for version
/// 2, and never the member's address, which an actor cannot dial. Version
/// 1 has no reply. A pair that the table closed since then gets no accept.
async fn reply<W: AsyncWrite + Unpin>(
    client: &mut W,
    version: u8,
    closed: &mut oneshot::Receiver<By>,
) -> Result<(), Refused> {
    if let Ok(by) = closed.try_recv() {
        return Err(Refused::Closed(by));
    }
    if version == preface::V2 {
        let accept = async {
            client.write_all(&[preface::ACCEPT, 0]).await?;
            client.flush().await
        };
        accept.await.map_err(Refused::ClientError)?;
    }
    Ok(())
}

/// Version 2 gets `03`. Version 1 has no reply, so it gets the close only.
async fn refuse(mut tls: Client, conn: &Conn, reason: &Refused) {
    conn.refused(reason);
    let close = async {
        if conn.version == Some(preface::V2) {
            tls.write_all(&[preface::UNKNOWN]).await?;
            tls.flush().await?;
        }
        tls.shutdown().await
    };
    let _ = timeout(CLOSE_GRACE, close).await;
}

struct End {
    by: By,
    cause: Option<String>,
    to_member: u64,
    to_client: u64,
}

/// Copies both ways. The end of one side closes the write side of the
/// other, and from that moment the other side has the time `drain` to end
/// too. The pair ends then, or on an error, or when `closed` names a
/// reason.
async fn splice(
    client: Client,
    member: TcpStream,
    mut closed: oneshot::Receiver<By>,
    drain: Duration,
) -> End {
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut member_read, mut member_write) = member.into_split();
    let (to_member, to_client) = (AtomicU64::new(0), AtomicU64::new(0));
    // A side that ended, in the order of the ends.
    let (ended, mut ends) = mpsc::unbounded_channel();
    let (by, cause) = {
        let up = pump(&mut client_read, &mut member_write, &to_member, || {
            let _ = ended.send(By::Client);
        });
        let down = pump(&mut member_read, &mut client_write, &to_client, || {
            let _ = ended.send(By::Member);
        });
        let both = async {
            tokio::try_join!(
                async { up.await.map_err(|error| format!("to_member: {error}")) },
                async { down.await.map_err(|error| format!("to_client: {error}")) },
            )
        };
        tokio::pin!(both);
        // The side that ended first, and the limit for the other side.
        let mut first: Option<(By, Instant)> = None;
        loop {
            let limit = async move {
                match first {
                    Some((_, limit)) => sleep_until(limit).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                by = &mut closed => break (by.unwrap_or(By::Shutdown), None),
                Some(side) = ends.recv(), if first.is_none() => {
                    first = Some((side, Instant::now() + drain));
                }
                () = limit => {
                    let side = first.map_or(By::Error, |(side, _)| side);
                    break (side, Some("drain_timeout".to_string()));
                }
                result = &mut both => {
                    let first = first.map(|(side, _)| side).or_else(|| ends.try_recv().ok());
                    break match first {
                        // After one side ended, an error is a result of that end.
                        Some(first) => (first, None),
                        None => (By::Error, result.err()),
                    };
                }
            }
        }
    };
    if cause.is_none() {
        let _ = timeout(CLOSE_GRACE, client_write.shutdown()).await;
    }
    End {
        by,
        cause,
        to_member: to_member.load(Ordering::Relaxed),
        to_client: to_client.load(Ordering::Relaxed),
    }
}

/// Copies until `from` ends. Then it calls `ended` and closes the write
/// side of `to`.
async fn pump<R, W>(
    from: &mut R,
    to: &mut W,
    count: &AtomicU64,
    ended: impl FnOnce(),
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0_u8; 16 * 1024];
    loop {
        let read = match from.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => read,
            // A TLS peer that closed with no close_notify.
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        };
        to.write_all(&buffer[..read]).await?;
        to.flush().await?;
        count.fetch_add(read as u64, Ordering::Relaxed);
    }
    ended();
    let _ = to.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_socket_of_a_pair_has_keepalive_and_no_delay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let socket = socket2::SockRef::from(&stream);
        assert!(!socket.keepalive().unwrap());
        tune(&stream);
        assert!(socket.keepalive().unwrap());
        assert!(stream.nodelay().unwrap());
    }

    #[tokio::test]
    async fn a_pair_that_the_table_closed_gets_no_accept() {
        let (close, mut closed) = oneshot::channel();
        close.send(By::Retired).unwrap();
        let mut client = Vec::new();
        let refused = reply(&mut client, preface::V2, &mut closed).await;
        assert!(matches!(refused, Err(Refused::Closed(By::Retired))));
        assert!(client.is_empty());
        // An open pair: version 2 gets the accept with no address.
        for (version, bytes) in [(preface::V2, &[0x01, 0x00][..]), (preface::V1, &[][..])] {
            let (_close, mut closed) = oneshot::channel();
            let mut client = Vec::new();
            assert!(reply(&mut client, version, &mut closed).await.is_ok());
            assert_eq!(client, bytes);
        }
    }
}
