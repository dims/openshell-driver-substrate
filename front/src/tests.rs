// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The front between a client, a driver and members that the tests play.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::version::TLS12;
use tokio_rustls::rustls::{
    ALL_VERSIONS, ClientConfig, HandshakeKind, RootCertStore, ServerConfig,
    SupportedProtocolVersion,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::api::{Admit, Api, Term};
use crate::front::{Config, Fatal, Front};
use crate::log::Log;
use crate::preface::{self, V1, V2};
use crate::tls;

type Client = tokio_rustls::client::TlsStream<TcpStream>;

const ROUTE: &str = "rt-0123456789abcdef0123456789abcdef";
const OTHER: &str = "rt-fedcba9876543210fedcba9876543210";
/// The name in the front's certificate.
const FRONT: &str = "openshell-front.test";
const ACCEPTED: [u8; 2] = [0x01, 0x00];
const REFUSED: [u8; 1] = [0x03];

/// A wait of a test for the front. It ends the test when the front hangs.
async fn within<T>(wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .expect("no answer in 10 s")
}

/// The bytes up to the clean end of `stream`.
async fn rest<S: AsyncRead + Unpin>(stream: &mut S) -> Vec<u8> {
    let mut bytes = Vec::new();
    within(stream.read_to_end(&mut bytes)).await.unwrap();
    bytes
}

struct Authority {
    issuer: Issuer<'static, KeyPair>,
    certificate: CertificateDer<'static>,
}

struct Identity {
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

impl Authority {
    fn new(name: &str) -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new([]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, name);
        let certificate = params.self_signed(&key).unwrap().der().clone();
        Self {
            issuer: Issuer::new(params, key),
            certificate,
        }
    }

    fn leaf(&self, name: &str) -> Identity {
        let key = KeyPair::generate().unwrap();
        let params = CertificateParams::new([name.to_string()]).unwrap();
        let certificate = params.signed_by(&key, &self.issuer).unwrap();
        Identity {
            chain: vec![certificate.der().clone()],
            key: PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
        }
    }
}

impl Identity {
    /// What the front sends to the driver for this leaf.
    fn sha256(&self) -> String {
        format!("{:x}", Sha256::digest(&self.chain[0]))
    }
}

/// A member's answer to a preface.
#[derive(Clone, Copy)]
enum Behavior {
    Accept(Option<SocketAddr>),
    Redirect(SocketAddr),
    Unknown,
    /// It reads the preface and sends nothing.
    Silent,
}

/// Version and route of a preface, and the connection after the reply.
type Served = (u8, String, TcpStream);

/// A member of the pool: a listener that reads a preface and answers it.
struct Member {
    address: SocketAddr,
    behavior: Mutex<Behavior>,
    /// Bytes that an accepting member sends in the same write as its reply.
    early: Mutex<Vec<u8>>,
    /// The member reads a preface and waits with its answer while this is
    /// true.
    hold: watch::Sender<bool>,
    /// All connections, in the order of the listener's queue.
    accepts: watch::Sender<usize>,
    /// The connections of `dials`, which start with no preface.
    probes: watch::Sender<usize>,
    served: tokio::sync::Mutex<mpsc::UnboundedReceiver<Served>>,
}

impl Member {
    fn start(listener: TcpListener) -> Arc<Self> {
        let (serve, served) = mpsc::unbounded_channel();
        let member = Arc::new(Self {
            address: listener.local_addr().unwrap(),
            behavior: Mutex::new(Behavior::Accept(None)),
            early: Mutex::default(),
            hold: watch::Sender::new(false),
            accepts: watch::Sender::new(0),
            probes: watch::Sender::new(0),
            served: tokio::sync::Mutex::new(served),
        });
        let this = member.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                this.accepts.send_modify(|accepts| *accepts += 1);
                tokio::spawn(this.clone().answer(stream, serve.clone()));
            }
        });
        member
    }

    async fn answer(self: Arc<Self>, mut stream: TcpStream, serve: mpsc::UnboundedSender<Served>) {
        let mut header = [0_u8; 6];
        if stream.read_exact(&mut header).await.is_err() {
            return;
        }
        if &header == b"PROBE!" {
            self.probes.send_modify(|probes| *probes += 1);
            return;
        }
        assert_eq!(&header[..4], b"OSRP");
        let mut route = vec![0_u8; usize::from(header[5])];
        stream.read_exact(&mut route).await.unwrap();
        released(&self.hold).await;
        let behavior = *self.behavior.lock().unwrap();
        let with_address = |code: u8, address: Option<SocketAddr>| {
            let address = address
                .map(|address| address.to_string())
                .unwrap_or_default();
            let mut reply = vec![code, u8::try_from(address.len()).unwrap()];
            reply.extend_from_slice(address.as_bytes());
            reply
        };
        let reply = match behavior {
            Behavior::Accept(named) => {
                let mut reply = with_address(0x01, named);
                reply.extend_from_slice(&self.early.lock().unwrap());
                reply
            }
            Behavior::Redirect(owner) => with_address(0x02, Some(owner)),
            Behavior::Unknown => vec![0x03],
            Behavior::Silent => Vec::new(),
        };
        if stream.write_all(&reply).await.is_err() {
            return;
        }
        if matches!(behavior, Behavior::Accept(_) | Behavior::Silent) {
            let route = String::from_utf8(route).unwrap();
            let _ = serve.send((header[4], route, stream));
        }
    }

    /// The next connection that this member accepted or holds in silence.
    async fn next(&self) -> Served {
        within(self.served.lock().await.recv()).await.unwrap()
    }

    /// The connections that the front made up to now. The listener's queue
    /// is in order, so when the probe of this call is seen, each connection
    /// before it is counted.
    async fn dials(&self) -> usize {
        let probes = *self.probes.borrow() + 1;
        let mut probe = TcpStream::connect(self.address).await.unwrap();
        probe.write_all(b"PROBE!").await.unwrap();
        let mut seen = self.probes.subscribe();
        within(seen.wait_for(|seen| *seen >= probes)).await.unwrap();
        *self.accepts.borrow() - probes
    }
}

/// What the driver answers to a call for the terms.
struct TermsAnswer {
    status: u16,
    boot: &'static str,
    revision: u64,
    /// The entry of each route that the answer names.
    routes: HashMap<&'static str, Value>,
}

/// The driver's API: a TLS listener that requires the front's client leaf.
struct Driver {
    address: SocketAddr,
    /// Route and leaf hash of each call of /v1/admit.
    admits: watch::Sender<Vec<(String, String)>>,
    /// The leaf hashes that get a grant. Each other one gets 403.
    leaves: Mutex<Vec<String>>,
    /// The addresses of the grants, in turn. The last one stays.
    owners: Mutex<VecDeque<SocketAddr>>,
    epoch: Mutex<u64>,
    /// A call of /v1/admit waits while this is true.
    hold_admit: watch::Sender<bool>,
    /// The routes of each call of /v1/terms.
    asked: watch::Sender<Vec<Vec<String>>>,
    hold_terms: watch::Sender<bool>,
    terms: Mutex<TermsAnswer>,
}

impl Driver {
    async fn start(tls: TlsAcceptor, leaf: String, owner: SocketAddr) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let driver = Arc::new(Self {
            address: listener.local_addr().unwrap(),
            admits: watch::Sender::new(Vec::new()),
            leaves: Mutex::new(vec![leaf]),
            owners: Mutex::new(VecDeque::from([owner])),
            epoch: Mutex::new(1),
            hold_admit: watch::Sender::new(false),
            asked: watch::Sender::new(Vec::new()),
            hold_terms: watch::Sender::new(false),
            terms: Mutex::new(TermsAnswer {
                status: 200,
                boot: "boot-1",
                revision: 1,
                routes: HashMap::new(),
            }),
        });
        let this = driver.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (this, tls) = (this.clone(), tls.clone());
                tokio::spawn(async move {
                    // A front with no client leaf, or with a wrong one, ends here.
                    let Ok(mut stream) = tls.accept(stream).await else {
                        return;
                    };
                    let (status, body) = this.answer(&mut stream).await;
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        driver
    }

    async fn answer<S: AsyncRead + Unpin>(&self, stream: &mut S) -> (u16, String) {
        let (method, path, body) = request(stream).await;
        match (method.as_str(), path.as_str()) {
            ("POST", "/v1/admit") => {
                let route = body["route"].as_str().unwrap().to_string();
                let leaf = body["leaf_sha256"].as_str().unwrap().to_string();
                self.admits
                    .send_modify(|admits| admits.push((route, leaf.clone())));
                released(&self.hold_admit).await;
                if !self.leaves.lock().unwrap().contains(&leaf) {
                    let body = json!({"reason": "the leaf is not the one of the launch"});
                    return (403, body.to_string());
                }
                let mut owners = self.owners.lock().unwrap();
                let owner = if owners.len() > 1 {
                    owners.pop_front().unwrap()
                } else {
                    owners[0]
                };
                let epoch = *self.epoch.lock().unwrap();
                let body = json!({"address": owner.to_string(), "epoch": epoch, "owner": "member"});
                (200, body.to_string())
            }
            ("POST", "/v1/terms") => {
                let routes: Vec<String> = serde_json::from_value(body["routes"].clone()).unwrap();
                self.asked.send_modify(|asked| asked.push(routes.clone()));
                released(&self.hold_terms).await;
                let terms = self.terms.lock().unwrap();
                let named = routes.iter().filter_map(|route| {
                    let entry = terms.routes.get(route.as_str())?;
                    Some((route.clone(), entry.clone()))
                });
                let named: serde_json::Map<String, Value> = named.collect();
                let body = json!({"boot": terms.boot, "revision": terms.revision, "routes": named});
                (terms.status, body.to_string())
            }
            _ => (404, "{}".to_string()),
        }
    }

    /// Waits for `count` calls of /v1/admit.
    async fn admitting(&self, count: usize) {
        let mut admits = self.admits.subscribe();
        within(admits.wait_for(|admits| admits.len() >= count))
            .await
            .unwrap();
    }

    /// What the driver answers to a call for the terms from now on.
    fn set_terms(
        &self,
        status: u16,
        boot: &'static str,
        revision: u64,
        routes: &[(&'static str, Value)],
    ) {
        *self.terms.lock().unwrap() = TermsAnswer {
            status,
            boot,
            revision,
            routes: routes.iter().cloned().collect(),
        };
    }

    /// Waits until the front has applied an answer that the driver made
    /// after this call began. The front makes one call at a time, so it has
    /// done so when the second call from now arrives. For a front that
    /// has a route in use.
    async fn terms_applied(&self) {
        let count = self.asked.borrow().len() + 2;
        let mut asked = self.asked.subscribe();
        within(asked.wait_for(|asked| asked.len() >= count))
            .await
            .unwrap();
    }

    /// Waits for a call for the terms that names `routes` and no other
    /// route.
    async fn asked_for(&self, routes: &[&str]) {
        let same = |named: &Vec<String>| {
            named.len() == routes.len()
                && routes.iter().all(|route| named.iter().any(|n| n == route))
        };
        let mut asked = self.asked.subscribe();
        within(asked.wait_for(|asked| asked.last().is_some_and(same)))
            .await
            .unwrap();
    }
}

async fn released(hold: &watch::Sender<bool>) {
    let mut hold = hold.subscribe();
    hold.wait_for(|held| !*held).await.unwrap();
}

/// Method, path and JSON body of one HTTP request.
async fn request<S: AsyncRead + Unpin>(stream: &mut S) -> (String, String, Value) {
    let (method, path, body) = raw_request(stream).await;
    (method, path, serde_json::from_slice(&body).unwrap())
}

/// Method, path and body of one HTTP request.
async fn raw_request<S: AsyncRead + Unpin>(stream: &mut S) -> (String, String, Vec<u8>) {
    let end_of_head = |raw: &[u8]| raw.windows(4).position(|window| window == b"\r\n\r\n");
    let mut raw = Vec::new();
    let mut need = usize::MAX;
    while raw.len() < need {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk).await.unwrap();
        assert!(count > 0, "the request ended early");
        raw.extend_from_slice(&chunk[..count]);
        if need == usize::MAX
            && let Some(end) = end_of_head(&raw)
        {
            let head = std::str::from_utf8(&raw[..end])
                .unwrap()
                .to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"));
            need = end + 4 + length.unwrap().trim().parse::<usize>().unwrap();
        }
    }
    let end = end_of_head(&raw).unwrap();
    let head = std::str::from_utf8(&raw[..end]).unwrap();
    let mut first = head.lines().next().unwrap().split(' ');
    let method = first.next().unwrap().to_string();
    let path = first.next().unwrap().to_string();
    (method, path, raw[end + 4..need].to_vec())
}

fn live(epoch: Option<u64>) -> Value {
    json!({"state": "live", "epoch": epoch, "owner": epoch.map(|_| "member")})
}

fn gone() -> Value {
    json!({"state": "gone"})
}

/// A front with its driver and one member.
struct World {
    front: SocketAddr,
    driver: Arc<Driver>,
    member: Arc<Member>,
    /// The issuer of the client certificates that the front trusts.
    agents: Authority,
    /// The issuer of the front's certificate.
    fronts: CertificateDer<'static>,
    /// The leaf that the driver admits.
    client: Identity,
    /// The lines of the front's log.
    log: watch::Sender<Vec<String>>,
    stop: Option<oneshot::Sender<()>>,
    done: JoinHandle<Result<(), Fatal>>,
}

impl World {
    async fn start(configure: impl FnOnce(&mut Config)) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        Self::with_member(listener, configure).await
    }

    async fn with_member(member: TcpListener, configure: impl FnOnce(&mut Config)) -> Self {
        Self::build(member, |config, _| configure(config), None).await
    }

    /// `configure` runs before the front starts. With `sweeper`, the front
    /// has no task that asks for the terms: it has a task that ends when
    /// the sender sends or goes away.
    async fn build(
        member: TcpListener,
        configure: impl FnOnce(&mut Config, &Driver),
        sweeper: Option<oneshot::Receiver<()>>,
    ) -> Self {
        let member = Member::start(member);
        let agents = Authority::new("agents");
        let client = agents.leaf("actor");
        let fronts = Authority::new("fronts");
        let drivers = Authority::new("drivers");
        let callers = Authority::new("callers");
        // The driver takes calls only from the front's client leaf.
        let leaf = drivers.leaf("127.0.0.1");
        let acceptor =
            tls::server(leaf.chain, leaf.key, vec![callers.certificate.clone()]).unwrap();
        let driver =
            Driver::start(TlsAcceptor::from(acceptor), client.sha256(), member.address).await;
        let caller = callers.leaf("front");
        let calls =
            tls::client(vec![drivers.certificate.clone()], caller.chain, caller.key).unwrap();
        let api = Api::new(&driver.address.to_string(), calls).unwrap();
        let leaf = fronts.leaf(FRONT);
        let server = tls::server(leaf.chain, leaf.key, vec![agents.certificate.clone()]).unwrap();
        let mut config = Config {
            member_port: member.address.port(),
            open_deadline: Duration::from_secs(5),
            terms_interval: Duration::from_millis(20),
            ..Config::default()
        };
        configure(&mut config, &driver);
        let log = watch::Sender::new(Vec::new());
        let lines = log.clone();
        let front = Front::new(
            config,
            server,
            api,
            Log::new(move |line| {
                println!("{line}");
                lines.send_modify(|lines| lines.push(line.to_string()));
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let stopped = async {
            let _ = stopped.await;
        };
        let asks = sweeper.is_none();
        let done = match sweeper {
            None => tokio::spawn(front.run(listener, stopped)),
            Some(end) => tokio::spawn(front.serve(listener, stopped, async {
                let _ = end.await;
            })),
        };
        let world = Self {
            front: address,
            driver,
            member,
            agents,
            fronts: fronts.certificate,
            client,
            log,
            stop: Some(stop),
            done,
        };
        // The call of the start is over, so each later call names a route.
        if asks && world.driver.terms.lock().unwrap().status == 200 {
            world.line(&["event=driver_api", "result=ok"]).await;
        }
        world
    }

    /// The lines of the front's log up to now that have each of `parts`.
    fn lines(&self, parts: &[&str]) -> Vec<String> {
        let has = |line: &&String| parts.iter().all(|part| line.contains(part));
        self.log.borrow().iter().filter(has).cloned().collect()
    }

    /// Waits for a line of the front's log that has each of `parts`.
    async fn line(&self, parts: &[&str]) -> String {
        let has = |line: &String| parts.iter().all(|part| line.contains(part));
        let mut log = self.log.subscribe();
        let lines = within(log.wait_for(|lines| lines.iter().any(has)))
            .await
            .unwrap();
        lines.iter().find(|line| has(line)).unwrap().clone()
    }

    /// The outer TLS to the front, with the leaf of `identity` or with none.
    async fn connect(&self, identity: Option<&Identity>) -> io::Result<Client> {
        self.connect_with(identity, ALL_VERSIONS).await
    }

    async fn connect_with(
        &self,
        identity: Option<&Identity>,
        versions: &[&'static SupportedProtocolVersion],
    ) -> io::Result<Client> {
        let mut roots = RootCertStore::empty();
        roots.add(self.fronts.clone()).unwrap();
        let config = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(versions)
            .unwrap()
            .with_root_certificates(roots);
        let config = match identity {
            Some(identity) => config
                .with_client_auth_cert(identity.chain.clone(), identity.key.clone_key())
                .unwrap(),
            None => config.with_no_client_auth(),
        };
        let tcp = TcpStream::connect(self.front).await?;
        let name = ServerName::try_from(FRONT).unwrap();
        TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
    }

    /// A connection of `identity` that sent `bytes`.
    async fn send(&self, identity: &Identity, bytes: &[u8]) -> Client {
        let mut client = within(self.connect(Some(identity))).await.unwrap();
        client.write_all(bytes).await.unwrap();
        client.flush().await.unwrap();
        client
    }

    /// A connection of the admitted leaf that sent the preface of `version`.
    async fn open(&self, version: u8, route: &str) -> Client {
        self.send(&self.client, &preface::encode(version, route))
            .await
    }

    /// A spliced pair for `route`: the client's end and the member's end.
    async fn pair(&self, route: &str) -> (Client, TcpStream) {
        let mut client = self.open(V2, route).await;
        let mut reply = [0_u8; 2];
        within(client.read_exact(&mut reply)).await.unwrap();
        assert_eq!(reply, ACCEPTED);
        let (_, named, member) = self.member.next().await;
        assert_eq!(named, route);
        (client, member)
    }

    /// A connection of `identity` that passes the TLS and gets the close
    /// with no byte. The front can close before it has the preface, which
    /// can reach the client as a reset.
    async fn closed_after_tls(&self, identity: &Identity) {
        let mut client = within(self.connect(Some(identity))).await.unwrap();
        let _ = client.write_all(&preface::encode(V2, ROUTE)).await;
        let _ = client.flush().await;
        let mut bytes = Vec::new();
        let _ = within(client.read_to_end(&mut bytes)).await;
        assert!(bytes.is_empty());
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider())
}

/// The number of the field `key` in a line of the log.
fn field(line: &str, key: &str) -> u64 {
    let value = line.split(' ').find_map(|part| part.strip_prefix(key));
    value.unwrap().parse().unwrap()
}

/// A few bytes each way: the pair is open.
async fn echo(client: &mut Client, member: &mut TcpStream) {
    client.write_all(b"ping").await.unwrap();
    client.flush().await.unwrap();
    let mut bytes = [0_u8; 4];
    within(member.read_exact(&mut bytes)).await.unwrap();
    assert_eq!(&bytes, b"ping");
    member.write_all(b"pong").await.unwrap();
    within(client.read_exact(&mut bytes)).await.unwrap();
    assert_eq!(&bytes, b"pong");
}

/// 4 MiB each way at the same time, with the same SHA-256 at the other end.
async fn transfer(client: &mut Client, member: &mut TcpStream) {
    fn noise(mut state: u64) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(4 * 1024 * 1024);
        while bytes.len() < 4 * 1024 * 1024 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            bytes.extend_from_slice(&state.to_le_bytes());
        }
        bytes
    }
    async fn write<W: AsyncWrite + Unpin>(to: &mut W, bytes: &[u8]) {
        to.write_all(bytes).await.unwrap();
        to.flush().await.unwrap();
    }
    async fn read<R: AsyncRead + Unpin>(from: &mut R, count: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; count];
        from.read_exact(&mut bytes).await.unwrap();
        bytes
    }
    let (up, down) = (noise(1), noise(2));
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut member_read, mut member_write) = member.split();
    let both = async {
        tokio::join!(
            write(&mut client_write, &up),
            write(&mut member_write, &down),
            read(&mut member_read, up.len()),
            read(&mut client_read, down.len()),
        )
    };
    let ((), (), at_member, at_client) = within(both).await;
    assert_eq!(Sha256::digest(&at_member), Sha256::digest(&up));
    assert_eq!(Sha256::digest(&at_client), Sha256::digest(&down));
}

#[test]
fn the_preface_has_the_bytes_of_openshell() {
    let preface = preface::encode(V2, ROUTE);
    assert_eq!(preface, b"OSRP\x02\x23rt-0123456789abcdef0123456789abcdef");
    assert_eq!(preface::encode(V1, ROUTE)[4], 1);
}

#[tokio::test]
async fn a_version_2_client_gets_the_accept_with_no_name_and_the_bytes_pass() {
    let world = World::start(|_| {}).await;
    // The member names itself. The name must not reach the client.
    let named = Some("10.1.2.3:5500".parse().unwrap());
    *world.member.behavior.lock().unwrap() = Behavior::Accept(named);
    let mut client = world.open(V2, ROUTE).await;
    let mut reply = [0_u8; 2];
    within(client.read_exact(&mut reply)).await.unwrap();
    assert_eq!(reply, ACCEPTED);
    let (version, route, mut member) = world.member.next().await;
    assert_eq!((version, route.as_str()), (2, ROUTE));
    let asked = [(ROUTE.to_string(), world.client.sha256())];
    assert_eq!(*world.driver.admits.borrow(), asked);
    transfer(&mut client, &mut member).await;
    // The end of the client is the end of the member's connection.
    drop(client);
    assert!(rest(&mut member).await.is_empty());
    // The driver is asked on each open.
    let _second = world.pair(ROUTE).await;
    assert_eq!(world.driver.admits.borrow().len(), 2);
    assert_eq!(world.member.dials().await, 2);
}

#[tokio::test]
async fn a_version_1_client_gets_no_reply_and_the_bytes_pass() {
    let world = World::start(|_| {}).await;
    let mut client = world.open(V1, ROUTE).await;
    let (version, route, mut member) = world.member.next().await;
    // The front asks the member with version 2 for each client.
    assert_eq!((version, route.as_str()), (2, ROUTE));
    member.write_all(b"the member is first").await.unwrap();
    let mut first = [0_u8; 19];
    within(client.read_exact(&mut first)).await.unwrap();
    assert_eq!(&first, b"the member is first");
    transfer(&mut client, &mut member).await;
    // The end of the member is the end of the client's connection.
    drop(member);
    assert!(rest(&mut client).await.is_empty());
}

#[tokio::test]
async fn the_bytes_after_a_preface_and_after_a_reply_are_kept() {
    for version in [V1, V2] {
        let world = World::start(|_| {}).await;
        *world.member.early.lock().unwrap() = b"early of the member".to_vec();
        let mut bytes = preface::encode(version, ROUTE);
        bytes.extend_from_slice(b"early of the client");
        let mut client = world.send(&world.client, &bytes).await;
        let (_, _, mut member) = world.member.next().await;
        let mut at_member = [0_u8; 19];
        within(member.read_exact(&mut at_member)).await.unwrap();
        assert_eq!(&at_member, b"early of the client");
        let reply: &[u8] = if version == V2 { &ACCEPTED } else { &[] };
        let mut at_client = vec![0_u8; reply.len() + 19];
        within(client.read_exact(&mut at_client)).await.unwrap();
        assert_eq!(at_client, [reply, &b"early of the member"[..]].concat());
    }
}

#[tokio::test]
async fn no_member_is_dialed_before_the_driver_admits() {
    let world = World::start(|_| {}).await;
    world.driver.hold_admit.send_replace(true);
    let mut client = world.open(V2, ROUTE).await;
    world.driver.admitting(1).await;
    assert_eq!(world.member.dials().await, 0);
    world.driver.hold_admit.send_replace(false);
    let mut reply = [0_u8; 2];
    within(client.read_exact(&mut reply)).await.unwrap();
    assert_eq!(reply, ACCEPTED);
    assert_eq!(world.member.dials().await, 1);
}

#[tokio::test]
async fn a_leaf_of_another_issuer_fails_the_handshake() {
    let world = World::start(|_| {}).await;
    let stranger = Authority::new("strangers").leaf("actor");
    for identity in [Some(&stranger), None] {
        // In TLS 1.3 the client's handshake ends before the server reads the
        // client's certificate, so the failure can show at the first read.
        let attempt = async {
            let mut client = world.connect(identity).await?;
            client.write_all(&preface::encode(V2, ROUTE)).await?;
            client.flush().await?;
            let mut bytes = Vec::new();
            client.read_to_end(&mut bytes).await?;
            Ok::<_, io::Error>(bytes)
        };
        within(attempt).await.unwrap_err();
    }
    assert!(world.driver.admits.borrow().is_empty());
    assert_eq!(world.member.dials().await, 0);
}

#[tokio::test]
async fn a_leaf_that_the_driver_refuses_gets_unknown_and_no_member_is_dialed() {
    let world = World::start(|_| {}).await;
    // The right issuer, so the handshake passes. The driver knows another leaf.
    let stranger = world.agents.leaf("actor");
    let mut client = world.send(&stranger, &preface::encode(V2, ROUTE)).await;
    assert_eq!(rest(&mut client).await, REFUSED);
    let asked = [(ROUTE.to_string(), stranger.sha256())];
    assert_eq!(*world.driver.admits.borrow(), asked);
    // Version 1 has no reply.
    let mut client = world.send(&stranger, &preface::encode(V1, ROUTE)).await;
    assert!(rest(&mut client).await.is_empty());
    assert_eq!(world.driver.admits.borrow().len(), 2);
    assert_eq!(world.member.dials().await, 0);
    // The log says the same: each refusal has the driver's answer, and no
    // line is a dial.
    let refused = ["event=refused", "reason=\"admit_403:"];
    world.line(&[refused[0], refused[1], "conn=2 "]).await;
    assert_eq!(world.lines(&refused).len(), 2);
    assert!(world.lines(&["event=dial"]).is_empty());
}

#[tokio::test]
async fn a_member_that_does_not_know_the_route_is_passed_on() {
    let world = World::start(|_| {}).await;
    *world.member.behavior.lock().unwrap() = Behavior::Unknown;
    let mut client = world.open(V2, ROUTE).await;
    assert_eq!(rest(&mut client).await, REFUSED);
    let mut client = world.open(V1, ROUTE).await;
    assert!(rest(&mut client).await.is_empty());
    // The front does not try the member again.
    assert_eq!(world.member.dials().await, 2);
}

#[tokio::test]
async fn an_address_with_another_port_is_not_dialed() {
    let world = World::start(|_| {}).await;
    let other = Member::start(TcpListener::bind("127.0.0.1:0").await.unwrap());
    *world.driver.owners.lock().unwrap() = VecDeque::from([other.address]);
    let mut client = world.open(V2, ROUTE).await;
    assert_eq!(rest(&mut client).await, REFUSED);
    assert_eq!(other.dials().await, 0);
}

/// Two members on the same port: one on each loopback address.
async fn two_members() -> (TcpListener, Arc<Member>) {
    for _ in 0..20 {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = first.local_addr().unwrap().port();
        if let Ok(second) = TcpListener::bind(("::1", port)).await {
            return (first, Member::start(second));
        }
    }
    panic!("no port is free on both loopback addresses");
}

#[tokio::test]
async fn a_redirect_is_followed_when_the_driver_names_that_owner() {
    let (first, second) = two_members().await;
    let world = World::with_member(first, |_| {}).await;
    *world.member.behavior.lock().unwrap() = Behavior::Redirect(second.address);
    *world.driver.owners.lock().unwrap() = VecDeque::from([world.member.address, second.address]);
    let mut client = world.open(V2, ROUTE).await;
    let mut reply = [0_u8; 2];
    within(client.read_exact(&mut reply)).await.unwrap();
    assert_eq!(reply, ACCEPTED);
    let (version, route, mut member) = second.next().await;
    assert_eq!((version, route.as_str()), (2, ROUTE));
    echo(&mut client, &mut member).await;
    assert_eq!(world.driver.admits.borrow().len(), 2);
    assert_eq!((world.member.dials().await, second.dials().await), (1, 1));
}

#[tokio::test]
async fn a_redirect_to_an_address_that_the_driver_does_not_name_is_refused() {
    let (first, second) = two_members().await;
    let world = World::with_member(first, |_| {}).await;
    *world.member.behavior.lock().unwrap() = Behavior::Redirect(second.address);
    // The driver names the first member both times.
    let mut client = world.open(V2, ROUTE).await;
    assert_eq!(rest(&mut client).await, REFUSED);
    assert_eq!(world.driver.admits.borrow().len(), 2);
    assert_eq!((world.member.dials().await, second.dials().await), (1, 0));
}

#[tokio::test]
async fn a_second_redirect_is_refused() {
    let (first, second) = two_members().await;
    let world = World::with_member(first, |_| {}).await;
    *world.member.behavior.lock().unwrap() = Behavior::Redirect(second.address);
    *second.behavior.lock().unwrap() = Behavior::Redirect(world.member.address);
    *world.driver.owners.lock().unwrap() = VecDeque::from([world.member.address, second.address]);
    let mut client = world.open(V2, ROUTE).await;
    assert_eq!(rest(&mut client).await, REFUSED);
    assert_eq!(world.driver.admits.borrow().len(), 2);
    assert_eq!((world.member.dials().await, second.dials().await), (1, 1));
}

#[tokio::test]
async fn the_open_has_one_deadline_for_all_steps() {
    let deadline = Duration::from_secs(2);
    let world = World::start(|config| config.open_deadline = deadline).await;
    // The driver answers when half of the deadline is gone and the member
    // does not answer. A deadline for each step would end the open one and
    // a half deadlines after the handshake. The times are long, so a
    // machine under load does not change the result.
    world.driver.hold_admit.send_replace(true);
    *world.member.behavior.lock().unwrap() = Behavior::Silent;
    let before = Instant::now();
    let mut client = within(world.connect(Some(&world.client))).await.unwrap();
    let connected = Instant::now();
    client.write_all(&preface::encode(V2, ROUTE)).await.unwrap();
    client.flush().await.unwrap();
    world.driver.admitting(1).await;
    // The wait is for a time of the clock: no event comes at this point.
    tokio::time::sleep_until((connected + deadline / 2).into()).await;
    world.driver.hold_admit.send_replace(false);
    assert_eq!(rest(&mut client).await, REFUSED);
    let (from_start, from_handshake) = (before.elapsed(), connected.elapsed());
    assert!(from_start >= deadline, "{from_start:?}");
    assert!(from_handshake < deadline * 3 / 2, "{from_handshake:?}");
    // The front dialed the member, and that connection is closed too.
    assert_eq!(world.member.dials().await, 1);
    let (_, _, mut member) = world.member.next().await;
    assert!(rest(&mut member).await.is_empty());
}

#[tokio::test]
async fn a_driver_that_does_not_answer_is_cut_at_the_deadline() {
    let deadline = Duration::from_millis(200);
    let world = World::start(|config| config.open_deadline = deadline).await;
    world.driver.hold_admit.send_replace(true);
    for (version, reply) in [(V2, &REFUSED[..]), (V1, &[][..])] {
        let started = Instant::now();
        let mut client = world.open(version, ROUTE).await;
        assert_eq!(rest(&mut client).await, reply);
        assert!(started.elapsed() >= deadline);
    }
    // A client that sends no preface gets the close.
    let mut client = world.send(&world.client, b"").await;
    assert!(rest(&mut client).await.is_empty());
    assert_eq!(world.member.dials().await, 0);
}

#[tokio::test]
async fn a_client_that_does_not_start_tls_is_closed() {
    let world = World::start(|config| config.handshake_timeout = Duration::from_millis(200)).await;
    let mut client = TcpStream::connect(world.front).await.unwrap();
    assert!(rest(&mut client).await.is_empty());
}

#[tokio::test]
async fn a_bad_preface_is_closed_with_no_reply_and_no_call() {
    let world = World::start(|_| {}).await;
    let with = |version: u8, handle: &str| {
        let mut preface = b"OSRP".to_vec();
        preface.push(version);
        preface.push(u8::try_from(handle.len()).unwrap());
        preface.extend_from_slice(handle.as_bytes());
        preface
    };
    let mut magic = with(2, ROUTE);
    magic[3] = b'Q';
    let bad = [
        magic,
        with(3, ROUTE),
        with(0, ROUTE),
        with(2, &"a".repeat(15)),
        with(2, &"a".repeat(65)),
        with(2, "RT-0123456789ABCDEF"),
        with(2, "rt_0123456789abcdef"),
    ];
    for preface in bad {
        let mut client = world.send(&world.client, &preface).await;
        // The front closes with bytes of the client not read, which can
        // reach the client as a reset.
        let mut bytes = Vec::new();
        let _ = within(client.read_to_end(&mut bytes)).await;
        assert!(bytes.is_empty(), "{preface:?}");
    }
    assert!(world.driver.admits.borrow().is_empty());
    // The shortest and the longest handle pass.
    for handle in ["a".repeat(16), "a".repeat(64)] {
        world.pair(&handle).await;
    }
    assert_eq!(world.driver.admits.borrow().len(), 2);
}

#[tokio::test]
async fn a_client_certificate_has_a_limit_of_opens_in_progress() {
    let world = World::start(|_| {}).await;
    // The driver admits a second certificate, for the other route.
    let other = world.agents.leaf("actor");
    world.driver.leaves.lock().unwrap().push(other.sha256());
    world.driver.hold_admit.send_replace(true);
    // Four opens of the first certificate, with the route of the second.
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(world.open(V2, OTHER).await);
    }
    world.driver.admitting(4).await;
    // Its fifth connection gets the close, for a route with no open.
    world.closed_after_tls(&world.client).await;
    let refused = ["event=refused", "conn=5 ", "reason=limit", "scope=leaf"];
    world.line(&refused).await;
    // The second certificate opens its route.
    let mut theirs = world.send(&other, &preface::encode(V2, OTHER)).await;
    world.driver.admitting(5).await;
    let asked = (OTHER.to_string(), other.sha256());
    assert_eq!(world.driver.admits.borrow()[4], asked);
    world.driver.hold_admit.send_replace(false);
    let mut reply = [0_u8; 2];
    for client in held.iter_mut().chain([&mut theirs]) {
        within(client.read_exact(&mut reply)).await.unwrap();
        assert_eq!(reply, ACCEPTED);
    }
    // An open that ended does not count.
    for _ in 0..5 {
        world.member.next().await;
    }
    world.pair(ROUTE).await;
}

#[tokio::test]
async fn the_front_has_a_limit_of_opens_in_progress() {
    let world = World::start(|config| config.max_opens = 2).await;
    // Two connections with no preface. An open is in progress from the end
    // of its TLS.
    let first = world.send(&world.client, b"").await;
    let _second = world.send(&world.client, b"").await;
    // The third connection has its TLS and gets the close.
    world.closed_after_tls(&world.client).await;
    let refused = ["event=refused", "conn=3 ", "reason=limit", "scope=total"];
    world.line(&refused).await;
    // An open that ended does not count, and a spliced pair is no open in
    // progress.
    drop(first);
    let ended = ["event=refused", "conn=1 ", "reason=bad_preface"];
    world.line(&ended).await;
    world.pair(ROUTE).await;
    world.pair(ROUTE).await;
}

#[tokio::test]
async fn the_handshakes_have_their_own_limit() {
    let limits = |config: &mut Config| (config.max_handshakes, config.max_opens) = (3, 2);
    let world = World::start(limits).await;
    // Two connections that do not start their TLS are no opens in progress.
    let _first = TcpStream::connect(world.front).await.unwrap();
    let _second = TcpStream::connect(world.front).await.unwrap();
    world.line(&["event=accept", "conn=2 "]).await;
    let (mut client, mut member) = world.pair(ROUTE).await;
    echo(&mut client, &mut member).await;
    // The handshake of the pair ended, so a third one has a place. With
    // it, no handshake has a place.
    let _third = TcpStream::connect(world.front).await.unwrap();
    world.line(&["event=accept", "conn=4 "]).await;
    assert!(within(world.connect(Some(&world.client))).await.is_err());
    let refused = [
        "event=refused",
        "conn=5 ",
        "reason=limit",
        "scope=handshake",
    ];
    world.line(&refused).await;
    assert!(world.lines(&["event=refused", "conn=4 "]).is_empty());
}

#[tokio::test]
async fn the_terms_of_the_driver_close_the_pairs_of_a_route() {
    let world = World::start(|_| {}).await;
    let (mut first, mut first_member) = world.pair(ROUTE).await;
    let (mut second, mut second_member) = world.pair(ROUTE).await;
    let (mut other, mut other_member) = world.pair(OTHER).await;
    // Answers that close nothing: no entry for the route, the epoch of the
    // pairs, no epoch, a state that is not known, a status that is not
    // 200, and a lower revision of the same boot.
    let nothing = [
        (200, 1, None),
        (200, 2, Some(live(Some(1)))),
        (200, 3, Some(live(None))),
        (200, 4, Some(json!({"state": "moving"}))),
        (500, 5, Some(gone())),
        (200, 3, Some(gone())),
    ];
    for (status, revision, entry) in nothing {
        let routes: Vec<_> = entry.into_iter().map(|entry| (ROUTE, entry)).collect();
        world.driver.set_terms(status, "boot-1", revision, &routes);
        world.driver.terms_applied().await;
        echo(&mut first, &mut first_member).await;
        echo(&mut second, &mut second_member).await;
    }
    // A greater epoch closes each pair of the route, and no other pair.
    let routes = [(ROUTE, live(Some(2))), (OTHER, live(Some(1)))];
    world.driver.set_terms(200, "boot-1", 6, &routes);
    assert!(rest(&mut first).await.is_empty());
    assert!(rest(&mut second).await.is_empty());
    assert!(rest(&mut first_member).await.is_empty());
    assert!(rest(&mut second_member).await.is_empty());
    world.driver.terms_applied().await;
    echo(&mut other, &mut other_member).await;
    // A new boot starts its revisions again. A route that is gone closes.
    world.driver.set_terms(200, "boot-2", 1, &[(OTHER, gone())]);
    assert!(rest(&mut other).await.is_empty());
    assert!(rest(&mut other_member).await.is_empty());
    // After the call of the start, each call named the routes that were
    // in use at that time.
    let asked = world.driver.asked.borrow().clone();
    assert!(asked[0].is_empty(), "{asked:?}");
    let later = &asked[1..];
    assert!(later.iter().all(|routes| !routes.is_empty()), "{asked:?}");
    let both = |routes: &Vec<String>| {
        [ROUTE, OTHER]
            .iter()
            .all(|route| routes.iter().any(|named| named == route))
    };
    assert!(asked.iter().any(both), "{asked:?}");
    assert_eq!(asked.last().unwrap(), &[OTHER]);
}

#[tokio::test]
async fn a_pair_installed_during_a_call_for_the_terms_is_closed_by_the_next_gone() {
    let world = World::start(|_| {}).await;
    let (mut first, mut first_member) = world.pair(ROUTE).await;
    // Hold the next call for the terms. It asks for the one route.
    world.driver.hold_terms.send_replace(true);
    let held = world.driver.asked.borrow().len();
    let mut asked = world.driver.asked.subscribe();
    within(asked.wait_for(|asked| asked.len() > held))
        .await
        .unwrap();
    assert_eq!(world.driver.asked.borrow()[held], [ROUTE]);
    // Two pairs come while the call waits: one of that route, one of another.
    let (mut late, _late_member) = world.pair(ROUTE).await;
    let (mut other, _other_member) = world.pair(OTHER).await;
    world
        .driver
        .set_terms(200, "boot-1", 2, &[(ROUTE, gone()), (OTHER, gone())]);
    world.driver.hold_terms.send_replace(false);
    // The answer of the held call names the first route only. The call
    // after it asks for the other route.
    assert!(rest(&mut first).await.is_empty());
    assert!(rest(&mut late).await.is_empty());
    assert!(rest(&mut other).await.is_empty());
    assert!(rest(&mut first_member).await.is_empty());
    let asked = world.driver.asked.borrow().clone();
    let other = |routes: &Vec<String>| routes.iter().any(|route| route == OTHER);
    assert!(
        !other(&asked[held]) && asked[held + 1..].iter().any(other),
        "{asked:?}"
    );
}

#[tokio::test]
async fn a_greater_epoch_closes_the_pairs_of_a_route_and_refuses_its_open_in_progress() {
    let world = World::start(|_| {}).await;
    let (mut first, _first_member) = world.pair(ROUTE).await;
    // The second open waits for its grant when the terms name epoch 2.
    world.driver.hold_admit.send_replace(true);
    let mut second = world.open(V2, ROUTE).await;
    world.driver.admitting(2).await;
    world
        .driver
        .set_terms(200, "boot-1", 2, &[(ROUTE, live(Some(2)))]);
    assert!(rest(&mut first).await.is_empty());
    // The driver's grant has epoch 1.
    world.driver.hold_admit.send_replace(false);
    assert_eq!(rest(&mut second).await, REFUSED);
    let (_, _, mut second_member) = world.member.next().await;
    assert!(rest(&mut second_member).await.is_empty());
    world
        .line(&["event=refused", "conn=2 ", "reason=term"])
        .await;
    // A grant with the epoch of the terms gets a pair.
    *world.driver.epoch.lock().unwrap() = 2;
    let (mut third, mut third_member) = world.pair(ROUTE).await;
    echo(&mut third, &mut third_member).await;
}

#[tokio::test]
async fn shutdown_closes_the_pairs_and_the_listener() {
    let mut world = World::start(|_| {}).await;
    let (mut client, mut member) = world.pair(ROUTE).await;
    world.stop.take().unwrap().send(()).unwrap();
    assert!(rest(&mut client).await.is_empty());
    assert!(rest(&mut member).await.is_empty());
    assert!(within(&mut world.done).await.unwrap().is_ok());
    assert!(TcpStream::connect(world.front).await.is_err());
}

#[tokio::test]
async fn gone_closes_the_pairs_of_a_route_and_refuses_its_open_in_progress() {
    let world = World::start(|_| {}).await;
    let (mut first, mut first_member) = world.pair(ROUTE).await;
    // The second open has its grant and waits for the member's answer.
    world.member.hold.send_replace(true);
    let mut second = world.open(V2, ROUTE).await;
    world.line(&["event=dial", "conn=2 ", "result=ok"]).await;
    // The route is gone. After that answer, no call for the terms is good.
    world.driver.set_terms(200, "boot-1", 2, &[(ROUTE, gone())]);
    assert!(rest(&mut first).await.is_empty());
    assert!(rest(&mut first_member).await.is_empty());
    world.driver.set_terms(500, "boot-1", 3, &[]);
    world.member.hold.send_replace(false);
    let mut reply = [0_u8; 1];
    within(second.read_exact(&mut reply)).await.unwrap();
    assert_eq!(reply, REFUSED);
    assert!(rest(&mut second).await.is_empty());
    let (_, _, mut second_member) = world.member.next().await;
    assert!(rest(&mut second_member).await.is_empty());
    world
        .line(&["event=refused", "conn=2 ", "reason=retired"])
        .await;
    assert!(world.lines(&["event=open", "conn=2 "]).is_empty());
}

/// An open of ROUTE, which has no pair, has its grant of epoch 1 and waits
/// for the answer of its member. The driver answers `entry` to a call for
/// the terms of the route, and no later call is good. Then the member
/// accepts the route. The open ends with the refusal `reason`.
async fn refused_with_no_pair_of_its_route(entry: Value, reason: &str) {
    let world = World::start(|_| {}).await;
    world.member.hold.send_replace(true);
    let mut client = world.open(V2, ROUTE).await;
    world.line(&["event=dial", "conn=1 ", "result=ok"]).await;
    // The front asks for the route of the open, and applies the answer.
    world.driver.asked_for(&[ROUTE]).await;
    world.driver.set_terms(200, "boot-1", 2, &[(ROUTE, entry)]);
    let applied = ["event=terms", "revision=2 ", "result=ok", "asked=1 "];
    world.line(&applied).await;
    // The calls fail from here. After the first one that failed, no answer
    // of the driver can close a pair.
    world.driver.set_terms(500, "boot-1", 3, &[]);
    world.line(&["event=terms", "result=error"]).await;
    world.member.hold.send_replace(false);
    let mut reply = [0_u8; 1];
    within(client.read_exact(&mut reply)).await.unwrap();
    assert_eq!(reply, REFUSED);
    assert!(rest(&mut client).await.is_empty());
    let (_, _, mut member) = world.member.next().await;
    assert!(rest(&mut member).await.is_empty());
    world.line(&["event=refused", "conn=1 ", reason]).await;
    assert!(world.lines(&["event=open", "conn=1 "]).is_empty());
}

#[tokio::test]
async fn gone_refuses_the_open_in_progress_of_a_route_with_no_pair() {
    refused_with_no_pair_of_its_route(gone(), "reason=retired").await;
}

#[tokio::test]
async fn a_greater_epoch_refuses_the_open_in_progress_of_a_route_with_no_pair() {
    refused_with_no_pair_of_its_route(live(Some(2)), "reason=term").await;
}

#[tokio::test]
async fn a_grant_with_a_greater_epoch_closes_the_older_pairs_of_the_route() {
    let world = World::start(|_| {}).await;
    let (mut first, mut first_member) = world.pair(ROUTE).await;
    let (mut other, mut other_member) = world.pair(OTHER).await;
    // The answers for the terms name no route, so they close no pair.
    *world.driver.epoch.lock().unwrap() = 2;
    let (mut second, mut second_member) = world.pair(ROUTE).await;
    assert!(rest(&mut first).await.is_empty());
    assert!(rest(&mut first_member).await.is_empty());
    world.line(&["event=closed", "conn=1 ", "by=term"]).await;
    echo(&mut second, &mut second_member).await;
    echo(&mut other, &mut other_member).await;
}

#[tokio::test]
async fn the_end_of_the_sweeper_is_the_end_of_the_front() {
    let (end, ended) = oneshot::channel();
    let member = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut world = World::build(member, |_, _| {}, Some(ended)).await;
    let (mut client, mut member) = world.pair(ROUTE).await;
    end.send(()).unwrap();
    assert!(rest(&mut client).await.is_empty());
    assert!(rest(&mut member).await.is_empty());
    assert!(within(&mut world.done).await.unwrap().is_err());
    let fatal = ["event=fatal", "cause=\"the sweeper ended\""];
    assert_eq!(world.lines(&fatal).len(), 1);
    assert!(TcpStream::connect(world.front).await.is_err());
}

#[tokio::test]
async fn the_calls_for_the_terms_that_fail_are_counted_and_close_no_pair() {
    let world = World::start(|_| {}).await;
    let (mut client, mut member) = world.pair(ROUTE).await;
    world.driver.set_terms(500, "boot-1", 1, &[]);
    let error = ["event=terms", "result=error"];
    world.line(&[error[0], error[1], "misses=3 "]).await;
    let failed = world.lines(&error);
    for (index, line) in failed.iter().enumerate() {
        assert_eq!(field(line, "misses="), index as u64 + 1, "{line}");
    }
    echo(&mut client, &mut member).await;
    // The answer of before the failures: it changes nothing, and the line
    // comes all the same.
    let routes = [(ROUTE, live(Some(1)))];
    world.driver.set_terms(200, "boot-1", 1, &routes);
    let good = ["event=terms", "result=ok", "recovered_after="];
    let good = world.line(&good).await;
    let failed = world.lines(&error).len() as u64;
    assert!(failed >= 3, "{good}");
    assert_eq!(field(&good, "recovered_after="), failed, "{good}");
    assert_eq!(field(&good, "closed="), 0, "{good}");
    // The next good calls say nothing.
    world.driver.terms_applied().await;
    assert_eq!(world.lines(&["recovered_after="]).len(), 1);
    echo(&mut client, &mut member).await;
}

#[tokio::test]
async fn the_stale_time_of_a_call_that_fails_is_from_the_last_good_call() {
    let world = World::start(|_| {}).await;
    let _pair = world.pair(ROUTE).await;
    // The driver answers no call from here on, and the clock of the test
    // goes on only while each task waits: each call ends at its limit.
    world.driver.hold_terms.send_replace(true);
    tokio::time::pause();
    let timeout = ["event=terms", "result=timeout"];
    let first = world.line(&[timeout[0], timeout[1], "misses=1 "]).await;
    let began = tokio::time::Instant::now();
    let third = world.line(&[timeout[0], timeout[1], "misses=3 "]).await;
    let between = began.elapsed().as_millis();
    let (first, third) = (field(&first, "stale_ms="), field(&third, "stale_ms="));
    assert!(
        between > 0 && u128::from(third) >= u128::from(first) + between,
        "{first} {third} {between}"
    );
}

#[tokio::test]
async fn the_front_asks_the_driver_from_its_start_until_one_call_is_good() {
    let member = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let failing = |_: &mut Config, driver: &Driver| driver.set_terms(500, "boot-1", 1, &[]);
    let world = World::build(member, failing, None).await;
    // The front has no route in use, so its calls name no route.
    let mut asked = world.driver.asked.subscribe();
    within(asked.wait_for(|asked| asked.len() >= 2))
        .await
        .unwrap();
    world
        .line(&["event=terms", "result=error", "misses=2 "])
        .await;
    assert!(world.lines(&["event=driver_api"]).is_empty());
    world.driver.set_terms(200, "boot-1", 1, &[]);
    world.line(&["event=driver_api", "result=ok", "ms="]).await;
    world
        .line(&["event=terms", "result=ok", "recovered_after="])
        .await;
    // From here a front with no route in use does not call. The wait is
    // for a time of the clock: a call that does not come is no event.
    let calls = world.driver.asked.borrow().len();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(world.driver.asked.borrow().len(), calls);
    assert!(world.driver.asked.borrow().iter().all(Vec::is_empty));
    // With a pair the calls go on, and the line of the start comes once.
    let _pair = world.pair(ROUTE).await;
    world.driver.asked_for(&[ROUTE]).await;
    world.driver.terms_applied().await;
    assert_eq!(world.lines(&["event=driver_api"]).len(), 1);
}

/// A front with `address` for its port that says ready. Its driver answers
/// 500 to each call for the terms, and the front has two such answers.
async fn with_no_answer(address: SocketAddr) -> World {
    let member = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let failing = move |config: &mut Config, driver: &Driver| {
        config.ready_listen = Some(address);
        driver.set_terms(500, "boot-1", 1, &[]);
    };
    let world = World::build(member, failing, None).await;
    let mut asked = world.driver.asked.subscribe();
    within(asked.wait_for(|asked| asked.len() >= 2))
        .await
        .unwrap();
    world
        .line(&["event=terms", "result=error", "misses=2 "])
        .await;
    world
}

#[tokio::test]
async fn the_port_that_says_ready_opens_at_the_first_answer_of_the_driver() {
    let world = with_no_answer("127.0.0.1:0".parse().unwrap()).await;
    assert!(world.lines(&["event=ready"]).is_empty());
    world.driver.set_terms(200, "boot-1", 1, &[]);
    let opened = world.line(&["event=ready", "address="]).await;
    let address = opened.rsplit_once("address=").unwrap().1;
    let address: SocketAddr = address.parse().unwrap();
    // After this line a front with no route in use says nothing.
    world
        .line(&["event=terms", "result=ok", "recovered_after="])
        .await;
    let lines = world.log.borrow().len();
    // The front is done with the first connection when the second one has
    // its close.
    for _ in 0..2 {
        let mut probe = within(TcpStream::connect(address)).await.unwrap();
        assert!(rest(&mut probe).await.is_empty());
    }
    assert_eq!(world.log.borrow().len(), lines);
    // The next answers of the driver open no port, and the port stays.
    let _pair = world.pair(ROUTE).await;
    world.driver.asked_for(&[ROUTE]).await;
    world.driver.terms_applied().await;
    assert_eq!(world.lines(&["event=ready"]).len(), 1);
    let mut probe = within(TcpStream::connect(address)).await.unwrap();
    assert!(rest(&mut probe).await.is_empty());
}

#[tokio::test]
async fn a_port_that_says_ready_and_does_not_open_is_the_end_of_the_front() {
    // The address has a listener of the test, so the front can have none.
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = taken.local_addr().unwrap();
    let mut world = with_no_answer(address).await;
    // Without an answer of the driver the front did not ask for the address.
    assert!(world.lines(&["event=fatal"]).is_empty());
    assert!(!world.done.is_finished());
    world.driver.set_terms(200, "boot-1", 1, &[]);
    assert!(within(&mut world.done).await.unwrap().is_err());
    let fatal = world.lines(&["event=fatal"]);
    let cause = format!("cause=\"the ready port {address}: ");
    assert!(fatal.len() == 1 && fatal[0].contains(&cause), "{fatal:?}");
    assert!(world.lines(&["event=ready"]).is_empty());
    assert!(TcpStream::connect(world.front).await.is_err());
}

/// The side of a pair that ends first.
#[derive(Clone, Copy)]
enum Side {
    Client,
    Member,
}

#[tokio::test]
async fn a_side_that_stays_open_after_the_end_of_the_other_side_is_closed() {
    for first in [Side::Client, Side::Member] {
        let world = World::start(|config| config.drain = Duration::from_millis(300)).await;
        let (mut client, mut member) = world.pair(ROUTE).await;
        // The calls for the terms go on with this pair.
        let _other = world.pair(OTHER).await;
        // One side ends. The other side gets the end and stays open.
        let by = match first {
            Side::Client => {
                client.shutdown().await.unwrap();
                assert!(rest(&mut member).await.is_empty());
                "by=client"
            }
            Side::Member => {
                member.shutdown().await.unwrap();
                assert!(rest(&mut client).await.is_empty());
                "by=member"
            }
        };
        let closed = ["event=closed", "conn=1 ", by, "cause=drain_timeout"];
        world.line(&closed).await;
        // The pair is not in the table.
        world.driver.asked_for(&[OTHER]).await;
    }
}

#[tokio::test]
async fn the_terms_close_a_pair_also_after_the_end_of_one_side() {
    // The time for the other side is 5 s.
    let world = World::start(|_| {}).await;
    let (mut client, mut member) = world.pair(ROUTE).await;
    client.shutdown().await.unwrap();
    assert!(rest(&mut member).await.is_empty());
    world.driver.set_terms(200, "boot-1", 2, &[(ROUTE, gone())]);
    world.line(&["event=closed", "conn=1 ", "by=retired"]).await;
}

/// Writes with no end. It returns when the other end is gone.
async fn flood<W: AsyncWrite + Unpin>(mut to: W) {
    let chunk = vec![0_u8; 64 * 1024];
    while to.write_all(&chunk).await.is_ok() {}
}

#[tokio::test]
async fn a_side_that_does_not_read_after_the_end_of_the_other_side_is_closed() {
    for first in [Side::Client, Side::Member] {
        let world = World::start(|config| config.drain = Duration::from_millis(300)).await;
        let (mut client, mut member) = world.pair(ROUTE).await;
        let _other = world.pair(OTHER).await;
        // One side ends its direction and reads nothing. The other side
        // writes, so the front's write to the first side stops.
        let (writer, by) = match first {
            Side::Client => {
                client.shutdown().await.unwrap();
                (tokio::spawn(flood(member)), "by=client")
            }
            Side::Member => {
                member.shutdown().await.unwrap();
                (tokio::spawn(flood(client)), "by=member")
            }
        };
        let closed = ["event=closed", "conn=1 ", by, "cause=drain_timeout"];
        world.line(&closed).await;
        world.driver.asked_for(&[OTHER]).await;
        // The front let go of both sockets, so the write fails.
        within(writer).await.unwrap();
    }
}

#[tokio::test]
async fn a_client_with_tls_1_2_fails_the_handshake() {
    let world = World::start(|_| {}).await;
    let old = [&TLS12];
    let old = world.connect_with(Some(&world.client), &old);
    assert!(within(old).await.is_err());
    world.line(&["event=tls_failed", "conn=1 "]).await;
    world.pair(ROUTE).await;
}

#[tokio::test]
async fn the_front_calls_no_driver_with_tls_1_2() {
    let (drivers, callers) = (Authority::new("drivers"), Authority::new("callers"));
    let leaf = drivers.leaf("127.0.0.1");
    let old = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(leaf.chain, leaf.key)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handshake = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        TlsAcceptor::from(Arc::new(old))
            .accept(stream)
            .await
            .is_ok()
    });
    let caller = callers.leaf("front");
    let calls = tls::client(vec![drivers.certificate.clone()], caller.chain, caller.key).unwrap();
    let api = Api::new(&address.to_string(), calls).unwrap();
    assert!(within(api.terms(&[])).await.is_err());
    assert!(!within(handshake).await.unwrap());
}

#[tokio::test]
async fn each_call_on_a_driver_that_keeps_sessions_is_a_full_handshake() {
    let (drivers, callers) = (Authority::new("drivers"), Authority::new("callers"));
    let leaf = drivers.leaf("127.0.0.1");
    let mut roots = RootCertStore::empty();
    roots.add(callers.certificate.clone()).unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider())
        .build()
        .unwrap();
    // The defaults of rustls: the server keeps sessions and sends tickets.
    let server = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(leaf.chain, leaf.key)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let kinds = tokio::spawn(async move {
        let mut kinds = Vec::new();
        for _ in 0..3 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(stream).await.unwrap();
            kinds.push(stream.get_ref().1.handshake_kind());
            request(&mut stream).await;
            let body = json!({"boot": "boot-1", "revision": 1, "routes": {}}).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
        }
        kinds
    });
    let caller = callers.leaf("front");
    let calls = tls::client(vec![drivers.certificate.clone()], caller.chain, caller.key).unwrap();
    let api = Api::new(&address.to_string(), calls).unwrap();
    for _ in 0..3 {
        within(api.terms(&[])).await.unwrap();
    }
    let kinds = within(kinds).await.unwrap();
    assert_eq!(kinds, [Some(HandshakeKind::Full); 3]);
}

/// The files of `front/contract`: the body of each request of the front and
/// of each reply form of the driver, by the question and by the status of
/// the reply. The newline at the end of a file is no part of the body.
mod contract {
    pub const ADMIT_REQUEST: &str = include_str!("../contract/admit-request.json").trim_ascii_end();
    pub const ADMIT_200: &str = include_str!("../contract/admit-200.json").trim_ascii_end();
    pub const ADMIT_403: &str = include_str!("../contract/admit-403.json").trim_ascii_end();
    pub const TERMS_REQUEST: &str = include_str!("../contract/terms-request.json").trim_ascii_end();
    pub const TERMS_200: &str = include_str!("../contract/terms-200.json").trim_ascii_end();
    pub const TERMS_500: &str = include_str!("../contract/terms-500.json").trim_ascii_end();
}

/// Method, path and body of each request of an `Api`.
type Requests = JoinHandle<Vec<[String; 3]>>;

/// An `Api` and its driver, which answers the calls in turn with
/// `replies`: a status and a body for each call.
async fn driver_that_replies(replies: Vec<(u16, &'static str)>) -> (Api, Requests) {
    let (drivers, callers) = (Authority::new("drivers"), Authority::new("callers"));
    let leaf = drivers.leaf("127.0.0.1");
    let server = tls::server(leaf.chain, leaf.key, vec![callers.certificate.clone()]).unwrap();
    let acceptor = TlsAcceptor::from(server);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (status, body) in replies {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(stream).await.unwrap();
            let (method, path, sent) = raw_request(&mut stream).await;
            requests.push([method, path, String::from_utf8(sent).unwrap()]);
            let response = format!(
                "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
        }
        requests
    });
    let caller = callers.leaf("front");
    let calls = tls::client(vec![drivers.certificate.clone()], caller.chain, caller.key).unwrap();
    (Api::new(&address.to_string(), calls).unwrap(), requests)
}

#[tokio::test]
async fn the_call_for_a_grant_sends_the_request_of_the_contract_and_reads_its_replies() {
    let replies = vec![(200, contract::ADMIT_200), (403, contract::ADMIT_403)];
    let (api, requests) = driver_that_replies(replies).await;
    let leaf = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    let Admit::Granted(grant) = within(api.admit(ROUTE, leaf)).await.unwrap() else {
        panic!("200 is no grant");
    };
    assert_eq!(
        (grant.address.as_str(), grant.epoch, grant.owner.as_str()),
        ("10.0.0.7:5500", 4, "3f9a1c0b7e2d4865")
    );
    let Admit::Denied(reason) = within(api.admit(ROUTE, leaf)).await.unwrap() else {
        panic!("403 is no refusal");
    };
    assert_eq!(reason, "another client certificate");

    let request = ["POST", "/v1/admit", contract::ADMIT_REQUEST].map(String::from);
    assert_eq!(within(requests).await.unwrap(), [request.clone(), request]);
}

#[tokio::test]
async fn the_call_for_the_terms_sends_the_request_of_the_contract_and_reads_its_replies() {
    let replies = vec![(200, contract::TERMS_200), (500, contract::TERMS_500)];
    let (api, requests) = driver_that_replies(replies).await;
    let never = "rt-00000000000000000000000000000000";
    let routes = [never, ROUTE, OTHER].map(String::from);

    let terms = within(api.terms(&routes)).await.unwrap();
    assert_eq!(
        (terms.boot.as_str(), terms.revision),
        ("5d1c0a3e9b7f2468", 7)
    );
    assert_eq!(terms.routes.len(), 3);
    assert!(matches!(terms.routes[never], Term::Gone));
    assert!(matches!(terms.routes[ROUTE], Term::Live { epoch: Some(4) }));
    assert!(matches!(terms.routes[OTHER], Term::Live { epoch: None }));
    // A reply that is not 200 has no terms.
    let failed = within(api.terms(&routes)).await.unwrap_err();
    assert_eq!(failed.to_string(), "status 500");

    let request = ["POST", "/v1/terms", contract::TERMS_REQUEST].map(String::from);
    assert_eq!(within(requests).await.unwrap(), [request.clone(), request]);
}

/// The control of a build with the feature `test-control`.
#[cfg(feature = "test-control")]
mod control {
    use super::*;

    /// The fields of a line of the log, with no time.
    fn fields(line: &str) -> &str {
        line.split_once(' ').unwrap().1
    }

    #[tokio::test]
    async fn the_control_keeps_a_pair_open_when_the_terms_name_a_greater_epoch() {
        let world = World::start(|config| config.keep_older_pairs = true).await;
        let (mut client, mut member) = world.pair(ROUTE).await;
        let routes = [(ROUTE, live(Some(2)))];
        world.driver.set_terms(200, "boot-1", 2, &routes);
        let line = world.line(&["event=would_close"]).await;
        let pair = format!("source=sweep conn=1 route={ROUTE} pair_epoch=1 epoch=2");
        assert_eq!(fields(&line), format!("event=would_close {pair}"));
        // The next answers name the same epoch. The pair stays, with one line.
        world.driver.terms_applied().await;
        echo(&mut client, &mut member).await;
        assert_eq!(world.lines(&["event=would_close"]).len(), 1);
        assert!(world.lines(&["event=closed"]).is_empty());
    }

    #[tokio::test]
    async fn the_control_keeps_a_pair_open_when_a_grant_has_a_greater_epoch() {
        let world = World::start(|config| config.keep_older_pairs = true).await;
        let (mut old, mut old_member) = world.pair(ROUTE).await;
        // The answers for the terms name no route.
        *world.driver.epoch.lock().unwrap() = 2;
        let (mut new, mut new_member) = world.pair(ROUTE).await;
        let line = world.line(&["event=would_close"]).await;
        let pair = format!("source=install conn=1 route={ROUTE} pair_epoch=1 epoch=2");
        assert_eq!(fields(&line), format!("event=would_close {pair}"));
        echo(&mut old, &mut old_member).await;
        echo(&mut new, &mut new_member).await;
        assert_eq!(world.lines(&["event=would_close"]).len(), 1);
        assert!(world.lines(&["event=closed"]).is_empty());
    }
}
