// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver and the agent in a sandbox's actor say to each other.
//!
//! The agent POSTs a [`Request`] to [`PATH`], and Substrate's egress puts the
//! actor's token on it. The request is in a NaCl box from the key of the
//! agent's container to the driver's key. That key is in the container's
//! environment ([`KEY_ENV`]), so the driver takes a request from a holder of
//! it only, and the key says which container sends the request. Each reader
//! of a template has that key, and it is the same in each actor: the box
//! names the actor of the agent next to the version, and the driver takes it
//! with the token of that actor only. The answer to [`Request::Ask`] is the
//! [`Manifest`] of the container, in a box from the driver's key to a key
//! that the agent makes for the question: only the one that asked reads it,
//! and the agent takes an answer from the driver only. That box names the
//! actor of the token and the container: an agent takes an answer for its
//! own container only.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddrV4;
use std::str::FromStr;

use crypto_box::SalsaBox;
use crypto_box::aead::{Aead, AeadCore, OsRng};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

pub const PATH: &str = "/v1/agent";

/// Each message carries it, and each side refuses another one. A change to
/// the form of a message changes it.
pub const VERSION: u32 = 11;

/// The variable in the environment of a container's first process that
/// holds the key of its agent: the 64 hexadecimal digits of a [`SecretKey`].
pub const KEY_ENV: &str = "OPENSHELL_SUBSTRATE_AGENT_KEY";

/// The container an agent is the first process of. Its name is the
/// container's name and the first argument of the agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Supervisor,
    Sandbox,
}

impl Role {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Supervisor => "supervisor",
            Self::Sandbox => "sandbox",
        }
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, String> {
        [Self::Supervisor, Self::Sandbox]
            .into_iter()
            .find(|role| role.name() == name)
            .ok_or_else(|| format!("{name:?} is not a role"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// The agent asks for the part of its container in the launch of the
    /// start that is under way. The reply is sealed to `key`, which the
    /// agent made for this question. The agent of the sandbox container
    /// names the directory that the workload starts in, and `tls_spki`: the
    /// lower-case hexadecimal digits of the DER SubjectPublicKeyInfo of the
    /// key of its TLS client (ECDSA P-256). The driver signs the client
    /// certificate of the [`Relay`] for that key.
    Ask {
        key: PublicKey,
        workdir: Option<String>,
        tls_spki: Option<String>,
    },
    /// The container has no child and gets none before the next start.
    /// `generation` is the one that ended or did not start. A container that
    /// can start no child names none. `code` is the exit code of a child
    /// that ended with one.
    Failed {
        generation: Option<String>,
        text: String,
        code: Option<i32>,
    },
}

/// What the box of a request holds. The actor stays next to the version in
/// each version: the driver reads it in a request that it cannot read.
#[derive(Serialize)]
struct RequestOut<'a> {
    version: u32,
    actor: &'a str,
    body: &'a Request,
}

#[derive(Deserialize)]
struct RequestIn {
    body: Request,
}

/// The actor that a box names.
#[derive(Deserialize)]
struct Named {
    actor: String,
}

impl Request {
    /// The request in a box from the key of the agent's container to the
    /// driver's key. The box names the uid of the agent's actor.
    pub fn seal(&self, actor: &str, driver: &PublicKey, container: &SecretKey) -> Vec<u8> {
        let out = RequestOut {
            version: VERSION,
            actor,
            body: self,
        };
        boxed(&encode(&out), driver, container)
    }

    /// The uid of the actor and the request in `sealed`, when a holder of
    /// the key `container` made the box for the driver's key and the box
    /// names an actor. Nothing for other bytes. The request is an error
    /// when the message has another version.
    pub fn open(
        sealed: &[u8],
        container: &PublicKey,
        driver: &SecretKey,
    ) -> Option<(String, Result<Self, String>)> {
        let json = unboxed(sealed, container, driver)?;
        let Named { actor } = serde_json::from_slice(&json).ok()?;
        Some((actor, decode(&json).map(|of: RequestIn| of.body)))
    }
}

/// What the box of a reply holds.
#[derive(Serialize)]
struct ReplyOut<'a> {
    version: u32,
    actor: &'a str,
    role: Role,
    body: &'a Manifest,
}

#[derive(Deserialize)]
struct ReplyIn {
    actor: String,
    role: Role,
    body: Manifest,
}

/// The part of one container in a launch. The agent applies it and knows
/// the meaning of none of its values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub generation: String,
    pub files: Vec<File>,
    /// Added to the agent's own environment for the child.
    pub env: BTreeMap<String, String>,
    pub argv: Vec<String>,
    /// The agent starts the child when this address listens.
    pub wait_listen: Option<Listen>,
    /// The agent runs this relay before it starts the child. A manifest
    /// with a relay has no `wait_listen`.
    pub relay: Option<Relay>,
}

/// A relay in the agent: each connection to `listen` becomes one TLS
/// connection to `host`, and the agent copies the bytes both ways.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relay {
    /// The address that the relay listens on: the guest's own address.
    pub listen: SocketAddrV4,
    /// The DNS name that the relay connects to, and the name in its TLS.
    pub host: String,
    pub port: u16,
    /// The only trust root of that TLS.
    pub ca_pem: String,
    /// The client certificate, which the driver signed for the `tls_spki`
    /// of the question.
    pub cert_pem: String,
}

/// The certificates are long and say nothing in a log.
impl fmt::Debug for Relay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Relay")
            .field("listen", &self.listen)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("ca_pem_bytes", &self.ca_pem.len())
            .field("cert_pem_bytes", &self.cert_pem.len())
            .finish()
    }
}

/// An address that the child of the other container listens on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listen {
    pub address: SocketAddrV4,
    /// The container gets no child when nothing listens there after this
    /// many seconds.
    pub seconds: u32,
}

impl Manifest {
    /// The manifest as the reply to a question, in a box from the driver's
    /// key to the key of the question. The box names the container that the
    /// driver made the reply for: the uid of the actor and the role.
    pub fn seal(
        &self,
        actor: &str,
        role: Role,
        question: &PublicKey,
        driver: &SecretKey,
    ) -> Vec<u8> {
        let out = ReplyOut {
            version: VERSION,
            actor,
            role,
            body: self,
        };
        boxed(&encode(&out), question, driver)
    }

    /// The manifest in `sealed`, when the driver made the box for the key
    /// of this question and for the container `role` of the actor `actor`.
    pub fn open(
        sealed: &[u8],
        driver: &PublicKey,
        question: &SecretKey,
        actor: &str,
        role: Role,
    ) -> Result<Self, String> {
        let json = unboxed(sealed, driver, question)
            .ok_or("the reply is not a box from the driver's key to the key of this question")?;
        let of: ReplyIn = decode(&json)?;
        if (of.actor.as_str(), of.role) != (actor, role) {
            return Err(format!(
                "the reply is for the {} container of actor {}",
                of.role.name(),
                of.actor
            ));
        }
        Ok(of.body)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub path: String,
    pub mode: u32,
    pub data: String,
}

/// The data is a credential in most files.
impl fmt::Debug for File {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("File")
            .field("path", &self.path)
            .field("mode", &format_args!("{:o}", self.mode))
            .field("bytes", &self.data.len())
            .finish()
    }
}

#[derive(Deserialize)]
struct Version {
    version: u32,
}

fn encode<T: Serialize>(message: &T) -> Vec<u8> {
    serde_json::to_vec(message).expect("a message has string keys only")
}

/// The message in `json`, when it has the version of this side.
fn decode<T: DeserializeOwned>(json: &[u8]) -> Result<T, String> {
    let Version { version } = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    if version != VERSION {
        return Err(format!(
            "the message has version {version} and this side has version {VERSION}"
        ));
    }
    serde_json::from_slice(json).map_err(|e| e.to_string())
}

/// An X25519 public key, written as 64 hexadecimal digits.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PublicKey(crypto_box::PublicKey);

/// An X25519 secret key. `openssl rand -hex 32` makes one.
#[derive(Clone, Debug)]
pub struct SecretKey(crypto_box::SecretKey);

impl SecretKey {
    pub fn generate() -> Self {
        Self(crypto_box::SecretKey::generate(&mut OsRng))
    }

    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.public_key())
    }

    /// The digits that `FromStr` reads, for the one that hands the key to
    /// its holder.
    pub fn hex(&self) -> String {
        hex(&self.0.to_bytes())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn key_bytes(hex: &str) -> Result<[u8; crypto_box::KEY_SIZE], String> {
    let digits = hex.as_bytes();
    if digits.len() != 2 * crypto_box::KEY_SIZE || !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err("a key is 64 hexadecimal digits".to_string());
    }
    let mut bytes = [0; crypto_box::KEY_SIZE];
    for (byte, pair) in bytes.iter_mut().zip(digits.chunks(2)) {
        let pair = std::str::from_utf8(pair).expect("hexadecimal digits are ASCII");
        *byte = u8::from_str_radix(pair, 16).expect("two hexadecimal digits are a byte");
    }
    Ok(bytes)
}

impl FromStr for SecretKey {
    type Err = String;

    fn from_str(hex: &str) -> Result<Self, String> {
        key_bytes(hex).map(|bytes| Self(bytes.into()))
    }
}

/// The points of low order, as libsodium lists them. A box to one of them
/// has one of a few keys, which everybody can make.
const LOW_ORDER: [&str; 7] = [
    "0000000000000000000000000000000000000000000000000000000000000000",
    "0100000000000000000000000000000000000000000000000000000000000000",
    "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
    "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
    "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
];

impl FromStr for PublicKey {
    type Err = String;

    fn from_str(digits: &str) -> Result<Self, String> {
        let bytes = key_bytes(digits)?;
        // X25519 does not read the top bit.
        let mut point = bytes;
        point[31] &= 0x7f;
        if LOW_ORDER.contains(&hex(&point).as_str()) {
            return Err("the key is a point of low order".to_string());
        }
        Ok(Self(bytes.into()))
    }
}

impl TryFrom<String> for PublicKey {
    type Error = String;

    fn try_from(hex: String) -> Result<Self, String> {
        hex.parse()
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex(self.0.as_bytes()))
    }
}

impl From<PublicKey> for String {
    fn from(key: PublicKey) -> Self {
        key.to_string()
    }
}

const NONCE_SIZE: usize = 24;

/// A nonce, then the box. The holder of either secret key opens it.
fn boxed(message: &[u8], to: &PublicKey, from: &SecretKey) -> Vec<u8> {
    let nonce = SalsaBox::generate_nonce(&mut OsRng);
    let boxed = SalsaBox::new(&to.0, &from.0)
        .encrypt(&nonce, message)
        .expect("a box with no associated data takes any message");
    [nonce.as_slice(), &boxed].concat()
}

fn unboxed(boxed: &[u8], from: &PublicKey, own: &SecretKey) -> Option<Vec<u8>> {
    let (nonce, boxed) = boxed.split_at_checked(NONCE_SIZE)?;
    SalsaBox::new(&from.0, &own.0)
        .decrypt(nonce.into(), boxed)
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 7748, section 6.1: Alice's keys.
    const SECRET: &str = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
    const PUBLIC: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";

    fn manifest() -> Manifest {
        Manifest {
            generation: "7".to_string(),
            files: vec![File {
                path: "/tmp/openshell-supervisor/auth.json".to_string(),
                mode: 0o600,
                data: "a token".to_string(),
            }],
            env: BTreeMap::from([("OPENSHELL_LOG_LEVEL".to_string(), "info".to_string())]),
            argv: vec!["/openshell-supervisor".to_string()],
            wait_listen: Some(Listen {
                address: "169.254.17.2:17777".parse().unwrap(),
                seconds: 60,
            }),
            relay: None,
        }
    }

    // Not a key: the form only.
    const SPKI: &str = "3059301306072a8648ce3d020106082a8648ce3d030107034200";

    fn relay() -> Relay {
        Relay {
            listen: "169.254.17.2:17777".parse().unwrap(),
            host: "front.openshell.svc.cluster.local".to_string(),
            port: 8443,
            ca_pem: "a root".to_string(),
            cert_pem: "a leaf".to_string(),
        }
    }

    fn ask() -> Request {
        Request::Ask {
            key: PUBLIC.parse().unwrap(),
            workdir: Some("/app".to_string()),
            tls_spki: Some(SPKI.to_string()),
        }
    }

    #[test]
    fn a_key_is_64_hexadecimal_digits() {
        let secret: SecretKey = SECRET.parse().unwrap();
        assert_eq!(secret.public().to_string(), PUBLIC);
        assert_eq!(secret.hex(), SECRET);
        assert_eq!(PUBLIC.parse::<PublicKey>().unwrap(), secret.public());
        assert_eq!(
            PUBLIC.to_uppercase().parse::<PublicKey>().unwrap(),
            secret.public()
        );
        for bad in [
            "",
            &PUBLIC[1..],
            &format!("{PUBLIC}0"),
            &format!("+{}", &PUBLIC[1..]),
            &format!("{}\n", &PUBLIC[1..]),
        ] {
            assert!(bad.parse::<PublicKey>().is_err(), "{bad:?}");
            assert!(bad.parse::<SecretKey>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_point_of_low_order_is_no_key() {
        // The number of keys that the boxes from eight keys to `point` have.
        let keys = |point: [u8; 32]| {
            let to = PublicKey(point.into());
            let mut boxes: Vec<Vec<u8>> = Vec::new();
            for digit in 1..=8 {
                let from = SecretKey([digit; 32].into());
                if !boxes.iter().any(|b| unboxed(b, &to, &from).is_some()) {
                    boxes.push(boxed(b"a launch", &to, &from));
                }
            }
            boxes.len()
        };
        assert_eq!(keys(key_bytes(PUBLIC).unwrap()), 8);
        for point in LOW_ORDER {
            let mut bytes = key_bytes(point).unwrap();
            // X25519 does not read the top bit.
            for top in [0, 0x80] {
                bytes[31] |= top;
                assert_eq!(
                    hex(&bytes).parse::<PublicKey>().unwrap_err(),
                    "the key is a point of low order"
                );
                assert!(keys(bytes) <= 4, "{point}");
            }
        }
        // The key of a question too.
        let json = format!(
            r#"{{"version":11,"body":{{"ask":{{"key":"{}","workdir":null,"tls_spki":null}}}}}}"#,
            LOW_ORDER[2]
        );
        let refused = request(&json).unwrap_err();
        assert!(
            refused.starts_with("the key is a point of low order"),
            "{refused}"
        );
    }

    /// The request in the text of a box.
    fn request(json: &str) -> Result<Request, String> {
        decode(json.as_bytes()).map(|of: RequestIn| of.body)
    }

    #[test]
    fn the_form_of_each_message_is_fixed() {
        let boxed = |request: &Request| {
            let out = RequestOut {
                version: VERSION,
                actor: "u1",
                body: request,
            };
            String::from_utf8(encode(&out)).unwrap()
        };
        let json = format!(
            concat!(
                r#"{{"version":11,"actor":"u1","#,
                r#""body":{{"ask":{{"key":"{}","workdir":"/app","tls_spki":"{}"}}}}}}"#
            ),
            PUBLIC, SPKI
        );
        assert_eq!(boxed(&ask()), json);
        assert_eq!(request(&json).unwrap(), ask());
        // The agent of the supervisor container names no directory and no
        // key of a TLS client.
        let json = json
            .replace(r#""/app""#, "null")
            .replace(&format!(r#""{SPKI}""#), "null");
        let Request::Ask {
            workdir, tls_spki, ..
        } = request(&json).unwrap()
        else {
            panic!("no question");
        };
        assert_eq!((workdir, tls_spki), (None, None));

        let failed = Request::Failed {
            generation: Some("7".to_string()),
            text: "the child ended with status 1".to_string(),
            code: Some(1),
        };
        let json = concat!(
            r#"{"version":11,"actor":"u1","#,
            r#""body":{"failed":{"generation":"7","text":"the child ended with status 1","code":1}}}"#
        );
        assert_eq!(boxed(&failed), json);
        assert_eq!(request(json).unwrap(), failed);

        let out = ReplyOut {
            version: VERSION,
            actor: "u1",
            role: Role::Sandbox,
            body: &manifest(),
        };
        assert_eq!(
            String::from_utf8(encode(&out)).unwrap(),
            concat!(
                r#"{"version":11,"actor":"u1","role":"sandbox","body":{"generation":"7","#,
                r#""files":[{"path":"/tmp/openshell-supervisor/auth.json","mode":384,"data":"a token"}],"#,
                r#""env":{"OPENSHELL_LOG_LEVEL":"info"},"argv":["/openshell-supervisor"],"#,
                r#""wait_listen":{"address":"169.254.17.2:17777","seconds":60},"relay":null}}"#
            )
        );

        // The manifest of a sandbox that reaches its supervisor through
        // the relay.
        let with_relay = Manifest {
            wait_listen: None,
            relay: Some(relay()),
            ..manifest()
        };
        let out = ReplyOut {
            version: VERSION,
            actor: "u1",
            role: Role::Sandbox,
            body: &with_relay,
        };
        let json = String::from_utf8(encode(&out)).unwrap();
        assert!(
            json.ends_with(concat!(
                r#""wait_listen":null,"relay":{"listen":"169.254.17.2:17777","#,
                r#""host":"front.openshell.svc.cluster.local","port":8443,"#,
                r#""ca_pem":"a root","cert_pem":"a leaf"}}}"#
            )),
            "{json}"
        );
        let read: ReplyIn = decode(json.as_bytes()).unwrap();
        assert_eq!(read.body, with_relay);
    }

    #[test]
    fn a_message_of_another_version_is_refused() {
        // A request of version 10 with the form of this version.
        let json = format!(
            r#"{{"version":10,"body":{{"ask":{{"key":"{PUBLIC}","workdir":null,"tls_spki":null}}}}}}"#
        );
        assert_eq!(
            request(&json).unwrap_err(),
            "the message has version 10 and this side has version 11"
        );
        // The body of a later version can have another form.
        assert_eq!(
            request(r#"{"version":12,"body":[]}"#).unwrap_err(),
            "the message has version 12 and this side has version 11"
        );
        assert!(request(&json.replace(r#""version":10,"#, "")).is_err());
    }

    fn keys() -> (SecretKey, SecretKey, SecretKey) {
        (
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
        )
    }

    #[test]
    fn a_request_opens_for_the_driver_with_the_key_of_its_container() {
        let (driver, container, other) = keys();
        let failed = Request::Failed {
            generation: None,
            text: "no child".to_string(),
            code: None,
        };
        for request in [ask(), failed] {
            let sealed = request.seal("u1", &driver.public(), &container);
            assert_eq!(
                Request::open(&sealed, &container.public(), &driver),
                Some(("u1".to_string(), Ok(request.clone())))
            );
            // The key of another container, and another driver.
            assert_eq!(Request::open(&sealed, &other.public(), &driver), None);
            assert_eq!(Request::open(&sealed, &container.public(), &other), None);
            // A request in no box.
            let plain = unboxed(&sealed, &container.public(), &driver).unwrap();
            assert_eq!(Request::open(&plain, &container.public(), &driver), None);
        }
    }

    #[test]
    fn a_request_of_another_version_names_its_actor() {
        let (driver, container, _) = keys();
        let open = |json: &[u8]| {
            let sealed = boxed(json, &driver.public(), &container);
            Request::open(&sealed, &container.public(), &driver)
        };
        // An agent of another version has the key of its container.
        assert_eq!(
            open(br#"{"version":12,"actor":"u1","body":[]}"#),
            Some((
                "u1".to_string(),
                Err("the message has version 12 and this side has version 11".to_string())
            ))
        );
        // A box that names no actor is no request.
        assert_eq!(open(br#"{"version":2,"body":"wait"}"#), None);
        assert_eq!(open(br#"{"version":11,"body":{"actor":"u1"}}"#), None);
        assert_eq!(open(b"no message"), None);
    }

    const SANDBOX: Role = Role::Sandbox;

    #[test]
    fn a_reply_opens_for_the_key_of_its_question_in_its_container() {
        let (driver, question, _) = keys();
        let seal = || manifest().seal("u1", SANDBOX, &question.public(), &driver);
        assert_eq!(
            Manifest::open(&seal(), &driver.public(), &question, "u1", SANDBOX).unwrap(),
            manifest()
        );
        assert_ne!(seal(), seal(), "each box has its own nonce");
    }

    #[test]
    fn a_reply_for_another_container_is_refused() {
        let (driver, question, _) = keys();
        let sealed = manifest().seal("u1", SANDBOX, &question.public(), &driver);
        let open = |actor, role| Manifest::open(&sealed, &driver.public(), &question, actor, role);
        // The token of another actor was on the question.
        assert_eq!(
            open("u2", SANDBOX).unwrap_err(),
            "the reply is for the sandbox container of actor u1"
        );
        // The question was in the box of the other container.
        assert_eq!(
            open("u1", Role::Supervisor).unwrap_err(),
            "the reply is for the sandbox container of actor u1"
        );
        assert!(open("u1", SANDBOX).is_ok());
    }

    #[test]
    fn a_reply_from_or_to_another_key_does_not_open() {
        let (driver, question, other) = keys();
        let reply = manifest();
        let sealed = reply.seal("u1", SANDBOX, &question.public(), &driver);
        // The reply to another question.
        assert_eq!(
            Manifest::open(&sealed, &driver.public(), &other, "u1", SANDBOX).unwrap_err(),
            "the reply is not a box from the driver's key to the key of this question"
        );
        assert!(Manifest::open(&sealed, &other.public(), &question, "u1", SANDBOX).is_err());
        // The holder of the key of a container has not the driver's key.
        let forged = reply.seal("u1", SANDBOX, &question.public(), &other);
        assert!(Manifest::open(&forged, &driver.public(), &question, "u1", SANDBOX).is_err());
    }

    #[test]
    fn a_changed_or_cut_box_does_not_open() {
        let (driver, question, container) = keys();
        let reply = manifest().seal("u1", SANDBOX, &question.public(), &driver);
        let request = ask().seal("u1", &driver.public(), &container);
        let opens = |sealed: &[u8], reply: bool| {
            if reply {
                Manifest::open(sealed, &driver.public(), &question, "u1", SANDBOX).is_ok()
            } else {
                Request::open(sealed, &container.public(), &driver).is_some()
            }
        };
        for (sealed, reply) in [(reply, true), (request, false)] {
            assert!(opens(&sealed, reply));
            for at in 0..sealed.len() {
                let mut changed = sealed.clone();
                changed[at] ^= 1;
                assert!(!opens(&changed, reply), "{at}");
            }
            for len in 0..sealed.len() {
                assert!(!opens(&sealed[..len], reply), "{len}");
            }
        }
    }

    #[test]
    fn a_file_prints_no_data_and_a_secret_key_prints_no_key() {
        let printed = format!("{:?}", manifest());
        assert!(printed.contains("auth.json"), "{printed}");
        assert!(!printed.contains("a token"), "{printed}");
        let printed = format!("{:?}", relay());
        assert!(printed.contains("front.openshell"), "{printed}");
        assert!(!printed.contains("a leaf"), "{printed}");
        let printed = format!("{:?}", SECRET.parse::<SecretKey>().unwrap());
        assert!(!printed.contains("7707"), "{printed}");
    }

    #[test]
    fn a_role_has_the_name_of_its_container() {
        for role in [Role::Supervisor, Role::Sandbox] {
            assert_eq!(role.name().parse::<Role>().unwrap(), role);
        }
        assert!("Supervisor".parse::<Role>().is_err());
    }
}
