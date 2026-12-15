// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The relay of the sandbox container. The runtime of the sandbox connects
//! to the guest's own address, and the only way out of the actor is
//! Substrate's egress, which takes a TLS connection by its server name. So
//! each connection to the relay becomes one TLS connection to the front,
//! with the client certificate of this boot, and the relay copies the bytes
//! both ways. It reads the meaning of none of them, and it holds none back:
//! what one side gives goes to the other side at once.
//!
//! The agent has no async runtime: each connection has a thread, which waits
//! in `poll(2)` for its two sockets.

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aws_lc_rs::encoding::{AsDer, PublicKeyX509Der};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::client::Resumption;
use rustls::crypto::aws_lc_rs::sign::any_ecdsa_type;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::sign::{CertifiedKey, SigningKey, SingleCertAndKey};
use rustls::{ClientConfig, ClientConnection, InconsistentKeys, RootCertStore};

use crate::{dns, http};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The TLS handshake with the front ends in this time.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The kernel asks a front that was silent for this long.
const KEEPALIVE: Duration = Duration::from_secs(60);
/// After one side ended: its last bytes go to the other side, and the other
/// side ends, in this time.
const DRAIN: Duration = Duration::from_secs(5);
/// One read. A TLS record holds this many bytes at most.
const CHUNK: usize = 16 * 1024;
/// Before the next accept, after one that failed.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// Where the lines of the relay go: one call for each line.
type Log = Arc<dyn Fn(String) + Send + Sync>;

/// The key of the agent's TLS client: ECDSA P-256. An agent makes one in
/// its boot, and the key is in the memory of the agent only.
pub struct Key {
    key: Arc<dyn SigningKey>,
    spki: String,
}

impl Key {
    pub fn generate() -> Result<Self, String> {
        let failed = "the generation of the TLS key failed";
        let pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING).map_err(|_| failed)?;
        let spki: PublicKeyX509Der<'_> = pair.public_key().as_der().map_err(|_| failed)?;
        // The document is zero after its use.
        let pkcs8 = pair.to_pkcs8v1().map_err(|_| failed)?;
        let der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8.as_ref()));
        let key = any_ecdsa_type(&der).map_err(|_| failed)?;
        let spki = spki.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        Ok(Self { key, spki })
    }

    /// The public key: the lower-case hexadecimal digits of its DER
    /// SubjectPublicKeyInfo. The driver signs a certificate for it.
    pub fn spki(&self) -> &str {
        &self.spki
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Key")
            .field("spki", &self.spki)
            .finish_non_exhaustive()
    }
}

/// The front of a relay, and the TLS of each connection to it.
pub struct Upstream {
    host: String,
    port: u16,
    name: ServerName<'static>,
    tls: Arc<ClientConfig>,
    /// Substrate's resolver in the actor.
    resolver: SocketAddrV4,
}

impl Upstream {
    /// The front that `relay` names. The client certificate of `relay` must
    /// be one certificate for `key`.
    pub fn new(relay: &wire::Relay, key: &Key, resolver: SocketAddrV4) -> Result<Self, String> {
        // The text of a PEM error can have a line of the certificate.
        let certificates = CertificateDer::pem_slice_iter(relay.cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "the client certificate is not PEM")?;
        if certificates.len() != 1 {
            return Err(format!(
                "the client certificate: the manifest has {} certificates and not one",
                certificates.len()
            ));
        }
        let certified = CertifiedKey::new(certificates, key.key.clone());
        certified.keys_match().map_err(|e| match e {
            rustls::Error::InconsistentKeys(InconsistentKeys::KeyMismatch) => {
                "the client certificate is for another key than the TLS key of this agent"
                    .to_string()
            }
            e => format!("the client certificate: {e}"),
        })?;
        let mut roots = RootCertStore::empty();
        for certificate in CertificateDer::pem_slice_iter(relay.ca_pem.as_bytes()) {
            let certificate = certificate.map_err(|_| "the CA of the front is not PEM")?;
            roots
                .add(certificate)
                .map_err(|e| format!("the CA of the front: {e}"))?;
        }
        if roots.is_empty() {
            return Err("the CA of the front has no certificate".to_string());
        }
        // The egress takes a connection by the name in its TLS.
        let name = match ServerName::try_from(relay.host.clone()) {
            Ok(name @ ServerName::DnsName(_)) => name,
            _ => return Err(format!("the host {:?} is not a DNS name", relay.host)),
        };
        let mut tls = ClientConfig::builder_with_provider(http::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(certified)));
        // Each connection shows the certificate.
        tls.resumption = Resumption::disabled();
        Ok(Self {
            host: relay.host.clone(),
            port: relay.port,
            name,
            tls: Arc::new(tls),
            resolver,
        })
    }

    /// A new connection to the front, the time of the lookup and the time
    /// of the connect. An error names its phase.
    fn connect(&self) -> Result<(TcpStream, Duration, Duration), (&'static str, io::Error)> {
        let begin = Instant::now();
        let address = dns::lookup(self.resolver, &self.host).map_err(|e| ("dns", e))?;
        let lookup = begin.elapsed();
        let begin = Instant::now();
        let address = SocketAddrV4::new(address, self.port).into();
        let socket = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
            .and_then(|socket| {
                keepalive(&socket)?;
                socket.set_nodelay(true)?;
                socket.set_nonblocking(true)?;
                Ok(socket)
            })
            .map_err(|e| ("tcp", e))?;
        Ok((socket, lookup, begin.elapsed()))
    }
}

#[cfg(target_os = "linux")]
const KEEPALIVE_IDLE: libc::c_int = libc::TCP_KEEPIDLE;
#[cfg(target_vendor = "apple")]
const KEEPALIVE_IDLE: libc::c_int = libc::TCP_KEEPALIVE;

/// The kernel asks the peer of `socket` after [`KEEPALIVE`] with no byte.
/// The time between two questions and their number are the kernel's.
fn keepalive(socket: &TcpStream) -> io::Result<()> {
    let seconds = libc::c_int::try_from(KEEPALIVE.as_secs()).map_err(io::Error::other)?;
    set_option(socket, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1)?;
    set_option(socket, libc::IPPROTO_TCP, KEEPALIVE_IDLE, seconds)
}

fn set_option(
    socket: &TcpStream,
    level: libc::c_int,
    name: libc::c_int,
    value: libc::c_int,
) -> io::Result<()> {
    // SAFETY: the option is one integer, and the kernel reads that many
    // bytes of it.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            name,
            (&raw const value).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// A relay that accepts. Its listener closes when this value goes.
#[derive(Debug)]
pub struct Listening {
    address: SocketAddrV4,
    /// The thread of the listener sees the end of this socket.
    stop: Option<UnixStream>,
    accepts: Option<JoinHandle<()>>,
}

impl Listening {
    /// The address of the listener.
    pub fn address(&self) -> SocketAddrV4 {
        self.address
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(accepts) = self.accepts.take() {
            let _ = accepts.join();
        }
    }
}

/// Listen on `listen` and relay each connection from that address to
/// `upstream`. `log` gets each line of the relay.
pub fn listen(
    listen: SocketAddrV4,
    upstream: Upstream,
    log: impl Fn(String) + Send + Sync + 'static,
) -> io::Result<Listening> {
    serve(listen, *listen.ip(), upstream, Arc::new(log))
}

/// As [`listen`]. `own` is the one address that the relay takes a
/// connection from.
fn serve(
    listen: SocketAddrV4,
    own: Ipv4Addr,
    upstream: Upstream,
    log: Log,
) -> io::Result<Listening> {
    if listen.ip().is_unspecified() {
        return Err(io::Error::other("a relay listens on one address"));
    }
    let listener = TcpListener::bind(listen)?;
    // A connection can go between the poll and the accept.
    listener.set_nonblocking(true)?;
    let SocketAddr::V4(address) = listener.local_addr()? else {
        return Err(io::Error::other("the listener has no IPv4 address"));
    };
    let (stop, stopped) = UnixStream::pair()?;
    log(format!("relay: listening on {address}"));
    let accepts = std::thread::Builder::new()
        .name("relay".to_string())
        .spawn(move || accept(&listener, &stopped, own, &Arc::new(upstream), &log))?;
    Ok(Listening {
        address,
        stop: Some(stop),
        accepts: Some(accepts),
    })
}

/// True when the relay takes a connection from `peer`: from the guest's own
/// address only.
fn takes(own: Ipv4Addr, peer: SocketAddr) -> bool {
    matches!(peer, SocketAddr::V4(peer) if *peer.ip() == own)
}

/// Give each connection to `listener` a thread, until the other end of
/// `stopped` goes.
fn accept(
    listener: &TcpListener,
    stopped: &UnixStream,
    own: Ipv4Addr,
    upstream: &Arc<Upstream>,
    log: &Log,
) {
    let mut number = 0u64;
    loop {
        let mut fds = [
            pollfd(listener, libc::POLLIN),
            pollfd(stopped, libc::POLLIN),
        ];
        if let Err(e) = poll(&mut fds, None) {
            log(format!("relay: the listener ends: {e}"));
            return;
        }
        if fds[1].revents != 0 {
            return;
        }
        let (runtime, peer) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
            Err(e) => {
                log(format!("relay: accept: {e}"));
                std::thread::sleep(ACCEPT_PAUSE);
                continue;
            }
        };
        let accepted = Instant::now();
        number += 1;
        if !takes(own, peer) {
            // Before any socket to the front.
            drop(runtime);
            log(format!("relay: c{number} refused peer {}", peer.ip()));
            continue;
        }
        let (upstream, of) = (upstream.clone(), log.clone());
        let thread = std::thread::Builder::new()
            .name(format!("relay-c{number}"))
            .spawn(move || connection(number, accepted, runtime, &upstream, &of));
        if let Err(e) = thread {
            log(format!("relay: c{number} got no thread: {e}"));
        }
    }
}

/// The lines of one connection.
struct Trace<'a> {
    number: u64,
    accepted: Instant,
    log: &'a Log,
}

impl Trace<'_> {
    fn say(&self, text: fmt::Arguments<'_>) {
        (self.log)(format!("relay: c{} {text}", self.number));
    }

    /// The milliseconds since the accept.
    fn ms(&self) -> u128 {
        self.accepted.elapsed().as_millis()
    }

    fn closed(&self, end: &End, up: u64, down: u64) {
        let (by, cause) = match end {
            End::Runtime(cause) => ("runtime", cause.as_deref()),
            End::Upstream(cause) => ("upstream", cause.as_deref()),
            End::Error(cause) => ("error", Some(cause.as_str())),
        };
        if let Some(cause) = cause {
            self.say(format_args!("cause: {cause}"));
        }
        self.say(format_args!(
            "closed by {by} after {:.3} s, {up} bytes up, {down} bytes down",
            self.accepted.elapsed().as_secs_f64()
        ));
    }
}

/// Why a connection ended: the side that ended it, with a text when that
/// was not the end of its bytes, or a failure of the relay or of the TLS.
enum End {
    Runtime(Option<String>),
    Upstream(Option<String>),
    Error(String),
}

/// True when the peer of a socket went away with no end of its bytes.
fn gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe
    )
}

fn runtime_failed(what: &str, e: &io::Error) -> End {
    let cause = format!("{what} the runtime: {e}");
    if gone(e) {
        End::Runtime(Some(cause))
    } else {
        End::Error(cause)
    }
}

fn upstream_failed(what: &str, e: &io::Error) -> End {
    let cause = format!("{what} upstream: {e}");
    if gone(e) {
        End::Upstream(Some(cause))
    } else {
        End::Error(cause)
    }
}

/// The bytes of one read that the other side did not take yet.
struct Chunk {
    bytes: Box<[u8]>,
    from: usize,
    to: usize,
}

impl Chunk {
    fn new() -> Self {
        Self {
            bytes: vec![0; CHUNK].into_boxed_slice(),
            from: 0,
            to: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.from == self.to
    }

    fn rest(&self) -> &[u8] {
        &self.bytes[self.from..self.to]
    }

    /// One read into the chunk, which is empty.
    fn fill(&mut self, read: impl FnOnce(&mut [u8]) -> io::Result<usize>) -> io::Result<usize> {
        (self.from, self.to) = (0, 0);
        self.to = read(&mut self.bytes)?;
        Ok(self.to)
    }

    fn took(&mut self, count: usize) {
        self.from += count;
    }
}

/// One connection of the runtime and its TLS connection to the front.
struct Pair {
    runtime: TcpStream,
    upstream: TcpStream,
    tls: ClientConnection,
    /// From the runtime, for the TLS.
    up: Chunk,
    /// From the TLS, for the runtime.
    down: Chunk,
    bytes_up: u64,
    bytes_down: u64,
    /// The socket of the front gave its end.
    upstream_ended: bool,
    /// The times of the lookup, of the connect, and the start of the
    /// handshake.
    lookup: Duration,
    connect: Duration,
    handshake: Instant,
    /// The handshake ended.
    ready: bool,
    /// The first byte of the front came.
    first: bool,
    /// The runtime has the first two bytes of the front.
    first_two: bool,
}

impl Pair {
    /// Move each byte that can move now. The end of the connection, when
    /// this was it.
    fn step(&mut self, trace: &Trace<'_>) -> Option<End> {
        loop {
            let mut moved = false;

            // From the front into the TLS. The TLS wants no more while the
            // runtime did not take what came, so the front waits then.
            if !self.upstream_ended && self.tls.wants_read() {
                match self.tls.read_tls(&mut self.upstream) {
                    Ok(0) => (self.upstream_ended, moved) = (true, true),
                    Ok(_) => {
                        moved = true;
                        if let Err(e) = self.tls.process_new_packets() {
                            // The alert for the front.
                            let _ = self.tls.write_tls(&mut self.upstream);
                            return Some(End::Error(e.to_string()));
                        }
                        if !self.ready && !self.tls.is_handshaking() {
                            self.ready = true;
                            trace.say(format_args!(
                                "upstream ready in {} ms (dns {}, tcp {}, tls {})",
                                trace.ms(),
                                self.lookup.as_millis(),
                                self.connect.as_millis(),
                                self.handshake.elapsed().as_millis()
                            ));
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => moved = true,
                    Err(e) => return Some(upstream_failed("the read from", &e)),
                }
            }

            // From the TLS to the runtime: each read at once.
            if self.down.is_empty() {
                match self.down.fill(|bytes| self.tls.reader().read(bytes)) {
                    // The front ended its TLS.
                    Ok(0) => return Some(End::Upstream(None)),
                    Ok(_) => {
                        moved = true;
                        if !self.first {
                            self.first = true;
                            trace.say(format_args!("first upstream byte after {} ms", trace.ms()));
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                        let cause = "upstream ended with no close_notify".to_string();
                        return Some(End::Upstream(Some(cause)));
                    }
                    Err(e) => return Some(End::Error(e.to_string())),
                }
            }
            if !self.down.is_empty() {
                match self.runtime.write(self.down.rest()) {
                    Ok(0) => return Some(End::Error("the runtime took no byte".to_string())),
                    Ok(count) => {
                        moved = true;
                        self.down.took(count);
                        self.bytes_down += count as u64;
                        if !self.first_two && self.bytes_down >= 2 {
                            self.first_two = true;
                            trace.say(format_args!(
                                "first 2 upstream bytes forwarded after {} ms",
                                trace.ms()
                            ));
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => moved = true,
                    Err(e) => return Some(runtime_failed("the write to", &e)),
                }
            }

            // From the runtime into the TLS. The TLS takes 64 KiB that the
            // front did not take yet, and the runtime waits then.
            if self.up.is_empty() {
                match self.up.fill(|bytes| self.runtime.read(bytes)) {
                    Ok(0) => return Some(End::Runtime(None)),
                    Ok(_) => moved = true,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == ErrorKind::Interrupted => moved = true,
                    Err(e) => return Some(runtime_failed("the read from", &e)),
                }
            }
            if !self.up.is_empty() {
                match self.tls.writer().write(self.up.rest()) {
                    Ok(count) => {
                        moved |= count != 0;
                        self.up.took(count);
                        self.bytes_up += count as u64;
                    }
                    Err(e) => return Some(End::Error(e.to_string())),
                }
            }

            // From the TLS to the front.
            while self.tls.wants_write() {
                match self.tls.write_tls(&mut self.upstream) {
                    Ok(0) => return Some(End::Error("upstream took no byte".to_string())),
                    Ok(_) => moved = true,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Some(upstream_failed("the write to", &e)),
                }
            }

            if !moved {
                return None;
            }
        }
    }

    /// Wait until a byte can move. False when none can at `deadline`.
    fn wait(&self, deadline: Option<Instant>) -> io::Result<bool> {
        let mut runtime = 0;
        if self.up.is_empty() {
            runtime |= libc::POLLIN;
        }
        if !self.down.is_empty() {
            runtime |= libc::POLLOUT;
        }
        let mut upstream = 0;
        if !self.upstream_ended && self.tls.wants_read() {
            upstream |= libc::POLLIN;
        }
        if self.tls.wants_write() {
            upstream |= libc::POLLOUT;
        }
        let mut fds = [
            pollfd(&self.runtime, runtime),
            pollfd(&self.upstream, upstream),
        ];
        poll(&mut fds, deadline)
    }

    /// After the end of the runtime: what it gave goes to the front, then
    /// the end of the TLS. False when the front did not take all of it by
    /// `deadline`.
    fn flush(&mut self, deadline: Instant) -> bool {
        self.tls.send_close_notify();
        while self.tls.wants_write() {
            match self.tls.write_tls(&mut self.upstream) {
                Ok(0) => return false,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    let mut fds = [pollfd(&self.upstream, libc::POLLOUT)];
                    if !matches!(poll(&mut fds, Some(deadline)), Ok(true)) {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
        true
    }
}

/// End the bytes to the peer of `socket`, then read to the end of its
/// bytes or to `deadline`. A close with bytes that nobody read is a reset,
/// and a reset can take from the peer what it did not read yet.
fn linger(mut socket: &TcpStream, deadline: Instant) {
    if socket.shutdown(Shutdown::Write).is_err() {
        return;
    }
    let mut unread = [0; 4096];
    // A peer that sends without an end does not hold the connection.
    while Instant::now() < deadline {
        match socket.read(&mut unread) {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let mut fds = [pollfd(socket, libc::POLLIN)];
                if !matches!(poll(&mut fds, Some(deadline)), Ok(true)) {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

/// One connection of the runtime, from its accept to its end.
fn connection(number: u64, accepted: Instant, runtime: TcpStream, to: &Upstream, log: &Log) {
    let trace = Trace {
        number,
        accepted,
        log,
    };
    let (upstream, lookup, connect) = match to.connect() {
        Ok(connected) => connected,
        Err((phase, e)) => {
            trace.say(format_args!("upstream failed in {phase}: {e}"));
            return;
        }
    };
    let handshake = Instant::now();
    let started = ClientConnection::new(to.tls.clone(), to.name.clone())
        .map_err(|e| e.to_string())
        .and_then(|tls| {
            runtime.set_nonblocking(true).map_err(|e| e.to_string())?;
            runtime.set_nodelay(true).map_err(|e| e.to_string())?;
            Ok(tls)
        });
    let tls = match started {
        Ok(tls) => tls,
        Err(e) => {
            trace.say(format_args!("upstream failed in tls: {e}"));
            return;
        }
    };
    let mut pair = Pair {
        runtime,
        upstream,
        tls,
        up: Chunk::new(),
        down: Chunk::new(),
        bytes_up: 0,
        bytes_down: 0,
        upstream_ended: false,
        lookup,
        connect,
        handshake,
        ready: false,
        first: false,
        first_two: false,
    };
    let end = loop {
        if let Some(end) = pair.step(&trace) {
            break end;
        }
        // A connection with no byte stays: the kernel asks the front.
        let deadline = (!pair.ready).then_some(handshake + HANDSHAKE_TIMEOUT);
        match pair.wait(deadline) {
            // A handshake that moves a byte now and then ends too.
            Ok(true) if deadline.is_none_or(|deadline| Instant::now() < deadline) => {}
            Ok(_) => {
                let seconds = HANDSHAKE_TIMEOUT.as_secs();
                break End::Error(format!("no end of the handshake after {seconds} s"));
            }
            Err(e) => break End::Error(format!("poll: {e}")),
        }
    };
    let mut end = match (pair.ready, end) {
        // The runtime went away in the handshake.
        (_, end @ End::Runtime(_)) | (true, end) => end,
        (false, End::Upstream(cause)) => {
            let cause = cause.unwrap_or_else(|| "upstream ended".to_string());
            trace.say(format_args!("upstream failed in tls: {cause}"));
            return;
        }
        (false, End::Error(cause)) => {
            trace.say(format_args!("upstream failed in tls: {cause}"));
            return;
        }
    };
    let deadline = Instant::now() + DRAIN;
    match &mut end {
        End::Runtime(cause) if pair.ready => {
            if pair.flush(deadline) {
                linger(&pair.upstream, deadline);
            } else if cause.is_none() {
                *cause = Some("upstream did not take the last bytes of the runtime".to_string());
            }
        }
        End::Upstream(_) => {
            // An end for an end. The runtime has each byte of the front.
            pair.tls.send_close_notify();
            let _ = pair.tls.write_tls(&mut pair.upstream);
            linger(&pair.runtime, deadline);
        }
        End::Runtime(_) | End::Error(_) => {}
    }
    let (up, down) = (pair.bytes_up, pair.bytes_down);
    drop(pair);
    trace.closed(&end, up, down);
}

fn pollfd(socket: &impl AsRawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        // The kernel names a socket that broke with any mask. No mask: the
        // relay cannot move a byte of it now, so it does not ask.
        fd: if events == 0 { -1 } else { socket.as_raw_fd() },
        events,
        revents: 0,
    }
}

/// Wait until one of `fds` has an event. False when none has at `deadline`.
fn poll(fds: &mut [libc::pollfd], deadline: Option<Instant>) -> io::Result<bool> {
    loop {
        let timeout = deadline.map_or(-1, |deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX)
        });
        // SAFETY: `fds` is that many values, and poll writes their `revents`.
        match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } {
            0 => return Ok(false),
            ready if ready > 0 => return Ok(true),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// What the tests of the agent make a front and a driver of.
#[cfg(test)]
pub(crate) mod testing {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, PublicKeyData};

    /// The start of the DER SubjectPublicKeyInfo of an ECDSA P-256 key: a
    /// sequence of 89 bytes, the algorithm id-ecPublicKey with the curve
    /// prime256v1, and a bit string of 66 bytes with no unused bit. The 65
    /// bytes of the point come after it.
    pub const SPKI_HEAD: [u8; 26] = [
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
    ];

    pub fn unhex(digits: &str) -> Vec<u8> {
        assert!(digits.len().is_multiple_of(2), "{digits}");
        (0..digits.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&digits[at..at + 2], 16).unwrap())
            .collect()
    }

    /// A CA: its certificate in PEM, and what signs with its key.
    pub fn ca() -> (String, Issuer<'static, KeyPair>) {
        let key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new([]).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let pem = ca.self_signed(&key).unwrap().pem();
        (pem, Issuer::new(ca, key))
    }

    /// The point of an ECDSA P-256 key.
    struct Point(Vec<u8>);

    impl PublicKeyData for Point {
        fn der_bytes(&self) -> &[u8] {
            &self.0
        }

        fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
            &rcgen::PKCS_ECDSA_P256_SHA256
        }
    }

    /// As the driver does it: a client certificate of the CA for the key
    /// that `spki` names, in PEM.
    pub fn leaf(spki: &str, ca: &Issuer<'static, KeyPair>) -> String {
        let spki = unhex(spki);
        assert_eq!(spki[..SPKI_HEAD.len()], SPKI_HEAD);
        CertificateParams::new([])
            .unwrap()
            .signed_by(&Point(spki[SPKI_HEAD.len()..].to_vec()), ca)
            .unwrap()
            .pem()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::net::UdpSocket;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, TryRecvError, channel};

    use rcgen::{CertificateParams, Issuer, KeyPair};
    use rustls::server::WebPkiClientVerifier;
    use rustls::{ServerConfig, ServerConnection, StreamOwned};

    use super::testing::{SPKI_HEAD, ca, leaf, unhex};
    use super::*;

    const LIMIT: Duration = Duration::from_secs(30);
    /// The name of the front. The resolver of a test gives 127.0.0.1 for it.
    const HOST: &str = "front.test";
    const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

    pub(crate) type Stream = StreamOwned<ServerConnection, TcpStream>;

    /// A CA, the TLS of a front with a certificate of it, and the key of an
    /// agent with the certificate that the driver signed for it.
    pub(crate) struct World {
        ca_pem: String,
        pub(crate) ca: Issuer<'static, KeyPair>,
        pub(crate) front: Arc<ServerConfig>,
        key: Key,
        cert_pem: String,
    }

    impl World {
        pub(crate) fn new() -> Self {
            let (ca_pem, ca) = ca();
            let front_key = KeyPair::generate().unwrap();
            let certificate = CertificateParams::new([HOST.to_string()])
                .unwrap()
                .signed_by(&front_key, &ca)
                .unwrap();
            let mut roots = RootCertStore::empty();
            for root in CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
                roots.add(root.unwrap()).unwrap();
            }
            // The front takes a client with a certificate of the CA only.
            let clients =
                WebPkiClientVerifier::builder_with_provider(roots.into(), http::provider())
                    .build()
                    .unwrap();
            let front = ServerConfig::builder_with_provider(http::provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_client_cert_verifier(clients)
                .with_single_cert(
                    vec![certificate.der().clone()],
                    PrivateKeyDer::try_from(front_key.serialize_der()).unwrap(),
                )
                .unwrap();
            let key = Key::generate().unwrap();
            let cert_pem = leaf(key.spki(), &ca);
            Self {
                ca_pem,
                ca,
                front: Arc::new(front),
                key,
                cert_pem,
            }
        }

        /// What the driver sends for a front on `port`.
        pub(crate) fn manifest(&self, port: u16) -> wire::Relay {
            wire::Relay {
                listen: SocketAddrV4::new(LOCAL, 0),
                host: HOST.to_string(),
                port,
                ca_pem: self.ca_pem.clone(),
                cert_pem: self.cert_pem.clone(),
            }
        }

        /// A relay to the front on `port` that takes a connection from
        /// `own`, its lines, and the number of its lookups.
        fn relay(
            &self,
            port: u16,
            own: Ipv4Addr,
        ) -> (Listening, Receiver<String>, Arc<AtomicUsize>) {
            let manifest = self.manifest(port);
            let (resolver, lookups) = resolver();
            let upstream = Upstream::new(&manifest, &self.key, resolver).unwrap();
            let (lines, said) = channel();
            // A connection can end after its test.
            let log: Log = Arc::new(move |line| drop(lines.send(line)));
            let relay = serve(manifest.listen, own, upstream, log).unwrap();
            let listening = said.recv_timeout(LIMIT).unwrap();
            assert_eq!(
                listening,
                format!("relay: listening on {}", relay.address())
            );
            assert_eq!(*relay.address().ip(), LOCAL);
            (relay, said, lookups)
        }
    }

    /// A resolver that gives 127.0.0.1 for each name, and the number of its
    /// answers.
    pub(crate) fn resolver() -> (SocketAddrV4, Arc<AtomicUsize>) {
        let socket = UdpSocket::bind((LOCAL, 0)).unwrap();
        let SocketAddr::V4(address) = socket.local_addr().unwrap() else {
            panic!("an IPv4 socket has an IPv4 address");
        };
        let answers = Arc::new(AtomicUsize::new(0));
        let count = answers.clone();
        std::thread::spawn(move || {
            loop {
                let mut packet = [0; 512];
                let (length, from) = socket.recv_from(&mut packet).unwrap();
                let mut answer = packet[..length].to_vec();
                // An answer with one record: a pointer to the name of the
                // question, A, IN, 30 s, 4 bytes.
                answer[2..4].copy_from_slice(&[0x81, 0x80]);
                answer[6..8].copy_from_slice(&[0, 1]);
                answer.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 127, 0, 0, 1]);
                count.fetch_add(1, Ordering::SeqCst);
                socket.send_to(&answer, from).unwrap();
            }
        });
        (address, answers)
    }

    /// A front that the test plays: `serve` gets each connection after its
    /// handshake. The port, and the number of the connections.
    pub(crate) fn front(
        tls: &Arc<ServerConfig>,
        serve: impl Fn(Stream) + Send + Sync + 'static,
    ) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind((LOCAL, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let (tls, count, serve) = (tls.clone(), connections.clone(), Arc::new(serve));
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let socket = socket.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                let (tls, serve) = (tls.clone(), serve.clone());
                std::thread::spawn(move || {
                    let mut stream = StreamOwned::new(ServerConnection::new(tls).unwrap(), socket);
                    while stream.conn.is_handshaking() {
                        // A client that refuses the front, or that the front
                        // refuses.
                        if stream.conn.complete_io(&mut stream.sock).is_err() {
                            return;
                        }
                    }
                    serve(stream);
                });
            }
        });
        (port, connections)
    }

    /// The end of the TLS and of the connection.
    fn end(mut stream: Stream) {
        stream.conn.send_close_notify();
        let _ = stream.conn.complete_io(&mut stream.sock);
    }

    /// The lines of the relay to the first one that has `part`.
    fn lines_to(said: &Receiver<String>, part: &str) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            let line = said
                .recv_timeout(LIMIT)
                .unwrap_or_else(|_| panic!("the relay says {part:?} after {lines:?}"));
            let last = line.contains(part);
            lines.push(line);
            if last {
                return lines;
            }
        }
    }

    /// Bytes with no pattern that a change of their order keeps.
    fn bytes(count: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        (0..count)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[3]
            })
            .collect()
    }

    fn sha256(bytes: &[u8]) -> Vec<u8> {
        aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes)
            .as_ref()
            .to_vec()
    }

    /// The text of `line` after the number of milliseconds or seconds that
    /// follows `before`.
    fn after_time<'a>(line: &'a str, before: &str) -> &'a str {
        let time = line
            .strip_prefix(before)
            .unwrap_or_else(|| panic!("{line:?} starts with {before:?}"));
        let digits = time
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap();
        assert_ne!(digits, 0, "{line}");
        &time[digits..]
    }

    #[test]
    fn the_key_of_the_tls_client_names_itself_as_a_der_public_key() {
        let key = Key::generate().unwrap();
        let spki = unhex(key.spki());
        assert_eq!(key.spki(), key.spki().to_lowercase());
        // An uncompressed point after the head.
        assert_eq!(spki.len(), 91);
        assert_eq!(spki[..26], SPKI_HEAD);
        assert_eq!(spki[26], 4);
        // The key that signs in the TLS has this public key.
        assert_eq!(key.key.public_key().unwrap().as_ref(), spki);
        assert_ne!(Key::generate().unwrap().spki(), key.spki());
        // A print has the public key only.
        let printed = format!("{key:?}");
        assert_eq!(printed, format!("Key {{ spki: {:?}, .. }}", key.spki()));
    }

    #[test]
    fn a_relay_starts_only_with_one_certificate_for_the_key_of_the_agent() {
        let world = World::new();
        let resolver = "127.0.0.1:53".parse().unwrap();
        let upstream = |change: &dyn Fn(&mut wire::Relay)| {
            let mut manifest = world.manifest(443);
            change(&mut manifest);
            Upstream::new(&manifest, &world.key, resolver).map(|_| ())
        };
        assert_eq!(upstream(&|_| ()), Ok(()));

        // A certificate of the same CA for the key of another boot.
        let other = leaf(Key::generate().unwrap().spki(), &world.ca);
        assert_eq!(
            upstream(&|manifest| manifest.cert_pem.clone_from(&other)).unwrap_err(),
            "the client certificate is for another key than the TLS key of this agent"
        );
        assert_eq!(
            upstream(&|manifest| manifest.cert_pem.push_str(&other)).unwrap_err(),
            "the client certificate: the manifest has 2 certificates and not one"
        );
        // The certificate of the agent is not the first one.
        assert_eq!(
            upstream(&|manifest| manifest.cert_pem.insert_str(0, &other)).unwrap_err(),
            "the client certificate: the manifest has 2 certificates and not one"
        );
        assert_eq!(
            upstream(&|manifest| manifest.cert_pem.clear()).unwrap_err(),
            "the client certificate: the manifest has 0 certificates and not one"
        );
        // The text of the refusal has no line of the certificate.
        let cut = &world.cert_pem[..world.cert_pem.len() / 2];
        assert_eq!(
            upstream(&|manifest| manifest.cert_pem = cut.to_string()).unwrap_err(),
            "the client certificate is not PEM"
        );
        assert_eq!(
            upstream(&|manifest| manifest.ca_pem = cut.to_string()).unwrap_err(),
            "the CA of the front is not PEM"
        );

        assert_eq!(
            upstream(&|manifest| manifest.ca_pem.clear()).unwrap_err(),
            "the CA of the front has no certificate"
        );
        // The egress takes a connection by the name in its TLS, and an
        // address is no name there.
        assert_eq!(
            upstream(&|manifest| manifest.host = "10.96.7.21".to_string()).unwrap_err(),
            "the host \"10.96.7.21\" is not a DNS name"
        );
    }

    #[test]
    fn a_connection_of_the_runtime_is_one_tls_connection_to_the_front_and_bytes_go_both_ways() {
        let world = World::new();
        // The front gives back each byte that comes.
        let (names, named) = channel();
        let (port, connections) = front(&world.front, move |mut stream| {
            let name = stream.conn.server_name().map(str::to_string);
            let client = stream.conn.peer_certificates().map(<[_]>::len);
            names.send((name, client)).unwrap();
            let mut chunk = vec![0; CHUNK];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return end(stream),
                    Ok(count) => stream.write_all(&chunk[..count]).unwrap(),
                }
            }
        });
        let (relay, said, lookups) = world.relay(port, LOCAL);

        let mut runtime = TcpStream::connect(relay.address()).unwrap();
        runtime.write_all(b"OSRP").unwrap();
        let mut reply = [0; 4];
        runtime.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"OSRP");
        // The TLS names the front, and the client has one certificate.
        assert_eq!(
            named.recv_timeout(LIMIT).unwrap(),
            (Some(HOST.to_string()), Some(1))
        );

        // 4 MiB each way at the same time: no byte goes away or changes its
        // place.
        let sent = bytes(4 << 20);
        let mut got = vec![0; sent.len()];
        std::thread::scope(|scope| {
            let (mut to, sent) = (runtime.try_clone().unwrap(), &sent);
            scope.spawn(move || to.write_all(sent).unwrap());
            runtime.read_exact(&mut got).unwrap();
        });
        assert_eq!(sha256(&got), sha256(&sent));

        // The runtime ends: the front gets the end of the TLS, and the
        // relay closes.
        drop(runtime);
        let lines = lines_to(&said, "closed by");
        let [ready, first, first_two, closed] = &lines[..] else {
            panic!("{lines:?}");
        };
        let rest = after_time(ready, "relay: c1 upstream ready in ");
        let rest = after_time(rest, " ms (dns ");
        let rest = after_time(rest, ", tcp ");
        assert_eq!(after_time(rest, ", tls "), ")");
        assert_eq!(
            after_time(first, "relay: c1 first upstream byte after "),
            " ms"
        );
        assert_eq!(
            after_time(
                first_two,
                "relay: c1 first 2 upstream bytes forwarded after "
            ),
            " ms"
        );
        let count = sent.len() + reply.len();
        assert_eq!(
            after_time(closed, "relay: c1 closed by runtime after "),
            format!(" s, {count} bytes up, {count} bytes down")
        );
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert_eq!(lookups.load(Ordering::SeqCst), 1);

        // The next connection is a new one to the front.
        let mut runtime = TcpStream::connect(relay.address()).unwrap();
        runtime.write_all(b"x").unwrap();
        runtime.read_exact(&mut reply[..1]).unwrap();
        drop(runtime);
        let lines = lines_to(&said, "closed by");
        assert_eq!(
            after_time(lines.last().unwrap(), "relay: c2 closed by runtime after "),
            " s, 1 bytes up, 1 bytes down"
        );
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        assert_eq!(lookups.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_bytes_of_the_runtime_before_its_end_go_to_the_front() {
        let world = World::new();
        // The front reads to the end of the TLS.
        let (ends, ended) = channel();
        let (port, _) = front(&world.front, move |mut stream| {
            let mut all = Vec::new();
            let clean = stream.read_to_end(&mut all).is_ok();
            ends.send((all.len(), sha256(&all), clean)).unwrap();
        });
        let (relay, said, _) = world.relay(port, LOCAL);

        let sent = bytes(1 << 20);
        let mut runtime = TcpStream::connect(relay.address()).unwrap();
        runtime.write_all(&sent).unwrap();
        drop(runtime);
        assert_eq!(
            ended.recv_timeout(LIMIT).unwrap(),
            (sent.len(), sha256(&sent), true)
        );
        let lines = lines_to(&said, "closed by");
        let [ready, closed] = &lines[..] else {
            panic!("{lines:?}");
        };
        assert!(ready.starts_with("relay: c1 upstream ready in "), "{ready}");
        assert_eq!(
            after_time(closed, "relay: c1 closed by runtime after "),
            " s, 1048576 bytes up, 0 bytes down"
        );
    }

    #[test]
    fn the_bytes_of_the_front_before_its_end_go_to_the_runtime() {
        let world = World::new();
        let sent = Arc::new(bytes(1 << 20));
        // The first byte of the runtime says how the front ends: with the
        // end of its TLS, or with the end of its socket only.
        let (port, _) = front(&world.front, {
            let sent = sent.clone();
            move |mut stream| {
                let mut clean = [0];
                stream.read_exact(&mut clean).unwrap();
                stream.write_all(&sent).unwrap();
                stream.flush().unwrap();
                if clean == [1] {
                    end(stream);
                }
            }
        });
        let (relay, said, _) = world.relay(port, LOCAL);

        for (number, clean) in [(1, true), (2, false)] {
            let mut runtime = TcpStream::connect(relay.address()).unwrap();
            runtime.write_all(&[u8::from(clean)]).unwrap();
            let mut got = Vec::new();
            runtime.read_to_end(&mut got).unwrap();
            assert_eq!((got.len(), sha256(&got)), (sent.len(), sha256(&sent)));
            drop(runtime);
            let lines = lines_to(&said, "closed by");
            let (closed, before) = lines.split_last().unwrap();
            assert_eq!(
                after_time(
                    closed,
                    &format!("relay: c{number} closed by upstream after ")
                ),
                " s, 1 bytes up, 1048576 bytes down"
            );
            let cause = format!("relay: c{number} cause: upstream ended with no close_notify");
            assert_eq!(before.last() == Some(&cause), !clean, "{lines:?}");
        }
    }

    #[test]
    fn each_read_goes_to_the_runtime_at_once_and_the_relay_counts_the_first_two_bytes() {
        let world = World::new();
        // The front sends one byte, and after a byte of the runtime it
        // sends a second one or ends.
        let (port, _) = front(&world.front, |mut stream| {
            stream.write_all(&[1]).unwrap();
            stream.flush().unwrap();
            let mut more = [0];
            stream.read_exact(&mut more).unwrap();
            if more == [1] {
                stream.write_all(&[2]).unwrap();
            }
            end(stream);
        });
        let (relay, said, _) = world.relay(port, LOCAL);

        for (number, more) in [(1, true), (2, false)] {
            let mut runtime = TcpStream::connect(relay.address()).unwrap();
            // The one byte comes while the front sends no other one.
            let mut byte = [0];
            runtime.read_exact(&mut byte).unwrap();
            assert_eq!(byte, [1]);
            let lines = lines_to(&said, "first upstream byte");
            assert!(
                lines.iter().all(|line| !line.contains("first 2")),
                "{lines:?}"
            );

            runtime.write_all(&[u8::from(more)]).unwrap();
            let mut rest = Vec::new();
            runtime.read_to_end(&mut rest).unwrap();
            assert_eq!(rest, if more { vec![2] } else { vec![] });
            drop(runtime);
            let lines = lines_to(&said, "closed by");
            let (closed, before) = lines.split_last().unwrap();
            // The line of two bytes comes with the second byte only.
            let first_two = format!("relay: c{number} first 2 upstream bytes forwarded after ");
            let counted = before.iter().filter(|line| line.starts_with(&first_two));
            assert_eq!(counted.count(), usize::from(more), "{lines:?}");
            assert_eq!(
                after_time(
                    closed,
                    &format!("relay: c{number} closed by upstream after ")
                ),
                format!(" s, 1 bytes up, {} bytes down", 1 + u8::from(more))
            );
        }
    }

    #[test]
    fn a_peer_with_another_address_gets_no_connection_to_the_front() {
        assert!(takes(LOCAL, "127.0.0.1:40000".parse().unwrap()));
        let own = Ipv4Addr::new(169, 254, 17, 2);
        assert!(takes(own, "169.254.17.2:40000".parse().unwrap()));
        for other in ["169.254.17.1:40000", "127.0.0.1:17777", "[::1]:40000"] {
            assert!(!takes(own, other.parse().unwrap()), "{other}");
        }

        let world = World::new();
        let (port, connections) = front(&world.front, end);
        // The relay takes its own address only, and the test comes from
        // another one.
        let (relay, said, lookups) = world.relay(port, own);
        let mut peer = TcpStream::connect(relay.address()).unwrap();
        let lines = lines_to(&said, "refused");
        assert_eq!(lines, ["relay: c1 refused peer 127.0.0.1"]);
        // The connection is closed. A reset is a close too.
        assert!(matches!(peer.read(&mut [0]), Ok(0) | Err(_)));
        assert_eq!(lookups.load(Ordering::SeqCst), 0);
        assert_eq!(connections.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_relay_takes_only_a_front_with_a_certificate_of_its_ca() {
        let (world, other) = (World::new(), World::new());
        let (port, _) = front(&other.front, end);
        let (relay, said, _) = world.relay(port, LOCAL);
        let mut runtime = TcpStream::connect(relay.address()).unwrap();
        runtime.write_all(b"OSRP").unwrap();
        assert!(matches!(runtime.read(&mut [0]), Ok(0) | Err(_)));
        let lines = lines_to(&said, "upstream failed");
        let [failed] = &lines[..] else {
            panic!("{lines:?}");
        };
        let refusal = "relay: c1 upstream failed in tls: invalid peer certificate";
        assert!(failed.starts_with(refusal), "{failed}");
    }

    #[test]
    fn the_relay_takes_no_front_below_tls_1_3() {
        let world = World::new();
        let key = KeyPair::generate().unwrap();
        let certificate = CertificateParams::new([HOST.to_string()])
            .unwrap()
            .signed_by(&key, &world.ca)
            .unwrap();
        let old = ServerConfig::builder_with_provider(http::provider())
            .with_protocol_versions(&[&rustls::version::TLS12])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
            )
            .unwrap();
        let (port, _) = front(&Arc::new(old), end);
        let (relay, said, _) = world.relay(port, LOCAL);
        let mut runtime = TcpStream::connect(relay.address()).unwrap();
        assert!(matches!(runtime.read(&mut [0]), Ok(0) | Err(_)));
        let lines = lines_to(&said, "upstream ");
        let [line] = &lines[..] else {
            panic!("{lines:?}");
        };
        assert!(
            line.starts_with("relay: c1 upstream failed in tls: "),
            "{line}"
        );
    }

    #[test]
    fn a_front_that_does_not_listen_closes_the_connection_of_the_runtime() {
        let world = World::new();
        // With the kernel's defaults, a bind of port 0 on loopback does not
        // get this port while the accepted connection is open.
        let listener = TcpListener::bind((LOCAL, 0)).unwrap();
        let silent = listener.local_addr().unwrap();
        let _near = TcpStream::connect(silent).unwrap();
        let _far = listener.accept().unwrap();
        drop(listener);
        // A process that another test starts has the listener until its exec.
        let deadline = Instant::now() + LIMIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "a listener stays on {silent}");
            match TcpStream::connect_timeout(&silent, left) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => break,
                // The listener can go in the middle of a connect.
                Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
                Err(e) => panic!("the connect to {silent}: {e}"),
            }
        }
        let (relay, said, _) = world.relay(silent.port(), LOCAL);
        let mut runtime = TcpStream::connect(relay.address()).unwrap();
        runtime.set_read_timeout(Some(LIMIT)).unwrap();
        // A signal ends a read that has a limit: `read_exact` reads again.
        let end = runtime.read_exact(&mut [0]).unwrap_err().kind();
        let closed = matches!(end, ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset);
        assert!(closed, "{end:?}");
        let lines = lines_to(&said, "upstream failed");
        let [failed] = &lines[..] else {
            panic!("{lines:?}");
        };
        let refusal = "relay: c1 upstream failed in tcp: ";
        assert!(failed.starts_with(refusal), "{failed}");
    }

    #[test]
    fn the_thread_of_the_listener_ends_with_the_relay() {
        let world = World::new();
        // The relay refuses the test, so no connection has a thread: the
        // thread of the listener has the only sender of the lines.
        let (relay, said, _) = world.relay(443, Ipv4Addr::new(169, 254, 17, 2));
        TcpStream::connect(relay.address()).unwrap();
        let lines = lines_to(&said, "refused");
        assert_eq!(lines, ["relay: c1 refused peer 127.0.0.1"]);
        assert_eq!(said.try_recv(), Err(TryRecvError::Empty));
        drop(relay);
        // The listener goes with the thread that has it.
        assert_eq!(said.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[test]
    fn a_relay_listens_on_one_address() {
        let world = World::new();
        let upstream = Upstream::new(
            &world.manifest(443),
            &world.key,
            "127.0.0.1:53".parse().unwrap(),
        );
        let refused = listen("0.0.0.0:0".parse().unwrap(), upstream.unwrap(), |_| ());
        assert_eq!(
            refused.err().unwrap().to_string(),
            "a relay listens on one address"
        );
    }

    #[test]
    fn the_kernel_asks_a_silent_front_after_a_minute() {
        let listener = TcpListener::bind((LOCAL, 0)).unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let option = |level, name| {
            let mut value: libc::c_int = 0;
            let mut size = size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: the kernel writes one integer and its size.
            let result = unsafe {
                libc::getsockopt(
                    socket.as_raw_fd(),
                    level,
                    name,
                    (&raw mut value).cast(),
                    &raw mut size,
                )
            };
            assert_eq!(result, 0);
            value
        };
        assert_eq!(option(libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0);
        keepalive(&socket).unwrap();
        assert_ne!(option(libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0);
        assert_eq!(option(libc::IPPROTO_TCP, KEEPALIVE_IDLE), 60);
    }

    #[test]
    fn a_byte_and_the_end_of_the_front_in_one_read_go_to_the_runtime() {
        let world = World::new();
        // One byte and the end of the TLS in one write, then the end of the
        // socket: a refusal of a route has this form.
        let (port, _) = front(&world.front, |mut stream| {
            stream.conn.writer().write_all(&[3]).unwrap();
            stream.conn.send_close_notify();
            let mut records = Vec::new();
            while stream.conn.wants_write() {
                stream.conn.write_tls(&mut records).unwrap();
            }
            stream.sock.write_all(&records).unwrap();
        });
        let (relay, said, _) = world.relay(port, LOCAL);
        let mut runtime = TcpStream::connect(relay.address()).unwrap();
        let mut got = Vec::new();
        runtime.read_to_end(&mut got).unwrap();
        assert_eq!(got, [3]);
        drop(runtime);
        let lines = lines_to(&said, "closed by");
        let [ready, first, closed] = &lines[..] else {
            panic!("{lines:?}");
        };
        assert!(ready.starts_with("relay: c1 upstream ready in "), "{ready}");
        assert_eq!(
            after_time(first, "relay: c1 first upstream byte after "),
            " ms"
        );
        // Fewer than two bytes: the last line has the count.
        assert_eq!(
            after_time(closed, "relay: c1 closed by upstream after "),
            " s, 0 bytes up, 1 bytes down"
        );
    }

    /// The processor time of this process.
    fn processor_time() -> Duration {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: getrusage fills the value.
        let usage = unsafe {
            libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr());
            usage.assume_init()
        };
        let time = |of: libc::timeval| {
            Duration::from_secs(u64::try_from(of.tv_sec).unwrap())
                + Duration::from_micros(u64::try_from(of.tv_usec).unwrap())
        };
        time(usage.ru_utime) + time(usage.ru_stime)
    }

    /// The process is idle for 1.5 s, after a time for the last byte that
    /// can move.
    fn idle(what: &str) {
        std::thread::sleep(Duration::from_millis(700));
        let before = processor_time();
        std::thread::sleep(Duration::from_millis(1500));
        let used = processor_time() - before;
        eprintln!("{what}: {used:?} of processor time in 1.5 s");
        assert!(used < Duration::from_millis(100), "{what}: {used:?}");
    }

    // Run it alone: `cargo test --lib no_processor_time -- --ignored
    // --nocapture`. Each other test of the process uses processor time.
    #[test]
    #[ignore = "it measures the processor time of the process over fixed waits"]
    fn a_connection_uses_no_processor_time_while_no_byte_can_move() {
        let world = World::new();
        // The first byte of the runtime says what the front does: 0 it is
        // silent, 1 it writes with no end.
        let (sockets, connected) = channel();
        let (port, _) = front(&world.front, move |mut stream| {
            let mut writes = [0];
            stream.read_exact(&mut writes).unwrap();
            sockets.send(stream.sock.try_clone().unwrap()).unwrap();
            if writes == [0] {
                let _ = stream.read(&mut [0]);
                return;
            }
            let chunk = bytes(CHUNK);
            while stream.write_all(&chunk).is_ok() {}
        });
        let (relay, said, _) = world.relay(port, LOCAL);
        let chunk = bytes(CHUNK);

        let mut silent = TcpStream::connect(relay.address()).unwrap();
        silent.write_all(&[0]).unwrap();
        let _front = connected.recv_timeout(LIMIT).unwrap();
        idle("a connection with no byte");

        let mut slow = TcpStream::connect(relay.address()).unwrap();
        slow.write_all(&[1]).unwrap();
        let front = connected.recv_timeout(LIMIT).unwrap();
        idle("the front writes and the runtime reads nothing");
        front.shutdown(Shutdown::Both).unwrap();
        idle("the same after the end of the front");
        // The runtime reads then: each byte that the relay had comes, in
        // whole chunks, and then the end.
        let mut got = Vec::new();
        slow.read_to_end(&mut got).unwrap();
        assert!(!got.is_empty());
        assert!(got.chunks(CHUNK).all(|part| part == chunk), "{}", got.len());
        drop(slow);
        let lines = lines_to(&said, "c2 closed by upstream");
        assert!(
            lines
                .last()
                .unwrap()
                .ends_with(&format!("{} bytes down", got.len()))
        );

        let mut fast = TcpStream::connect(relay.address()).unwrap();
        fast.write_all(&[0]).unwrap();
        let _front = connected.recv_timeout(LIMIT).unwrap();
        // Until the way to the front takes no byte for 300 ms.
        fast.set_nonblocking(true).unwrap();
        let (begin, mut last) = (Instant::now(), Instant::now());
        while last.elapsed() < Duration::from_millis(300) {
            assert!(begin.elapsed() < LIMIT, "the way to the front is full");
            match fast.write(&chunk) {
                Ok(count) if count != 0 => last = Instant::now(),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        idle("the runtime writes and the front reads nothing");
        drop(fast);
        idle("the same after the end of the runtime");
    }
}
