// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the driver and the agent in a sandbox's actor say to each other.
//!
//! The agent POSTs a [`Request`] to [`PATH`], and Substrate's egress puts the
//! actor's token on it. The answer to [`Request::Ask`] is a [`Reply`] in a
//! NaCl box, from the driver's key to the key of the agent's container. That
//! key is in the container's environment ([`KEY_ENV`]). Another holder of the
//! actor's token and a reader of the hop cannot read the answer, and the
//! agent takes one from the driver only.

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
pub const VERSION: u32 = 2;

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
    /// The agent runs generation `have`, or no child. The reply is sealed
    /// to the key of the container of `role`.
    Ask { role: Role, have: Option<String> },
    /// The container has no child and gets none before the next start.
    /// `generation` is the one that ended or did not start. A container that
    /// can start no child names none.
    Failed {
        role: Role,
        generation: Option<String>,
        text: String,
    },
}

impl Request {
    pub fn to_json(&self) -> Vec<u8> {
        encode(self)
    }

    pub fn from_json(json: &[u8]) -> Result<Self, String> {
        decode(json)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// The agent runs what the driver holds for it.
    Keep,
    /// Nothing for this role yet. The agent asks again.
    Wait,
    /// The agent replaces its child and the child's files with these.
    Run(Manifest),
}

/// One generation of one container. The agent applies it and knows the
/// meaning of none of its values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub generation: String,
    pub files: Vec<File>,
    /// Added to the agent's own environment for the child.
    pub env: BTreeMap<String, String>,
    pub argv: Vec<String>,
    /// The agent runs the generation only when this address listens.
    pub wait_listen: Option<SocketAddrV4>,
    /// From SIGTERM to SIGKILL, when a later generation replaces this child.
    pub stop_grace_secs: u64,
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

#[derive(Serialize)]
struct Outgoing<'a, T> {
    version: u32,
    body: &'a T,
}

#[derive(Deserialize)]
struct Version {
    version: u32,
}

#[derive(Deserialize)]
struct Incoming<T> {
    body: T,
}

fn encode<T: Serialize>(body: &T) -> Vec<u8> {
    let message = Outgoing {
        version: VERSION,
        body,
    };
    serde_json::to_vec(&message).expect("a message has string keys only")
}

fn decode<T: DeserializeOwned>(json: &[u8]) -> Result<T, String> {
    let Version { version } = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    if version != VERSION {
        return Err(format!(
            "the message has version {version} and this side has version {VERSION}"
        ));
    }
    serde_json::from_slice(json)
        .map(|message: Incoming<T>| message.body)
        .map_err(|e| e.to_string())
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

impl FromStr for PublicKey {
    type Err = String;

    fn from_str(hex: &str) -> Result<Self, String> {
        key_bytes(hex).map(|bytes| Self(bytes.into()))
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

/// `reply` in a box: a nonce, then the box. Only the holder of `to` opens
/// it, and only the holder of `from` can have made it.
pub fn seal(reply: &Reply, to: &PublicKey, from: &SecretKey) -> Vec<u8> {
    let nonce = SalsaBox::generate_nonce(&mut OsRng);
    let boxed = SalsaBox::new(&to.0, &from.0)
        .encrypt(&nonce, encode(reply).as_slice())
        .expect("a box with no associated data takes any message");
    [nonce.as_slice(), &boxed].concat()
}

/// The reply in `sealed`, when the holder of `from` made the box for `own`.
pub fn open(sealed: &[u8], from: &PublicKey, own: &SecretKey) -> Result<Reply, String> {
    let (nonce, boxed) = sealed
        .split_at_checked(NONCE_SIZE)
        .ok_or("the reply is shorter than a nonce")?;
    let json = SalsaBox::new(&from.0, &own.0)
        .decrypt(nonce.into(), boxed)
        .map_err(|_| "the reply is not a box from the driver's key to this agent's key")?;
    decode(&json)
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
            wait_listen: Some("169.254.17.2:17777".parse().unwrap()),
            stop_grace_secs: 10,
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
    fn the_form_of_each_message_is_fixed() {
        let ask = Request::Ask {
            role: Role::Supervisor,
            have: None,
        };
        let json = r#"{"version":2,"body":{"ask":{"role":"supervisor","have":null}}}"#;
        assert_eq!(String::from_utf8(ask.to_json()).unwrap(), json);
        assert_eq!(Request::from_json(json.as_bytes()).unwrap(), ask);

        let failed = Request::Failed {
            role: Role::Sandbox,
            generation: Some("7".to_string()),
            text: "the child ended with status 1".to_string(),
        };
        let json = r#"{"version":2,"body":{"failed":{"role":"sandbox","generation":"7","text":"the child ended with status 1"}}}"#;
        assert_eq!(String::from_utf8(failed.to_json()).unwrap(), json);
        assert_eq!(Request::from_json(json.as_bytes()).unwrap(), failed);

        assert_eq!(
            String::from_utf8(encode(&Reply::Keep)).unwrap(),
            r#"{"version":2,"body":"keep"}"#
        );
        assert_eq!(
            String::from_utf8(encode(&Reply::Wait)).unwrap(),
            r#"{"version":2,"body":"wait"}"#
        );
        assert_eq!(
            String::from_utf8(encode(&Reply::Run(manifest()))).unwrap(),
            concat!(
                r#"{"version":2,"body":{"run":{"generation":"7","#,
                r#""files":[{"path":"/tmp/openshell-supervisor/auth.json","mode":384,"data":"a token"}],"#,
                r#""env":{"OPENSHELL_LOG_LEVEL":"info"},"argv":["/openshell-supervisor"],"#,
                r#""wait_listen":"169.254.17.2:17777","stop_grace_secs":10}}}"#
            )
        );
    }

    #[test]
    fn a_message_of_another_version_is_refused() {
        // The question of version 1 named the key for its reply.
        let json = format!(
            r#"{{"version":1,"body":{{"ask":{{"role":"supervisor","have":null,"key":"{PUBLIC}"}}}}}}"#
        );
        assert_eq!(
            Request::from_json(json.as_bytes()).unwrap_err(),
            "the message has version 1 and this side has version 2"
        );
        // The body of a later version can have another form.
        assert_eq!(
            Request::from_json(br#"{"version":3,"body":[]}"#).unwrap_err(),
            "the message has version 3 and this side has version 2"
        );
        assert!(Request::from_json(br#"{"body":"keep"}"#).is_err());
    }

    #[test]
    fn a_reply_opens_for_the_key_it_is_sealed_to() {
        let (driver, agent) = (SecretKey::generate(), SecretKey::generate());
        for reply in [Reply::Keep, Reply::Wait, Reply::Run(manifest())] {
            let sealed = seal(&reply, &agent.public(), &driver);
            assert_eq!(open(&sealed, &driver.public(), &agent).unwrap(), reply);
        }
        let (first, second) = (
            seal(&Reply::Keep, &agent.public(), &driver),
            seal(&Reply::Keep, &agent.public(), &driver),
        );
        assert_ne!(first, second, "each box has its own nonce");
    }

    #[test]
    fn a_box_from_or_to_another_key_does_not_open() {
        let (driver, agent, other) = (
            SecretKey::generate(),
            SecretKey::generate(),
            SecretKey::generate(),
        );
        let sealed = seal(&Reply::Run(manifest()), &agent.public(), &driver);
        assert!(open(&sealed, &driver.public(), &other).is_err());
        assert!(open(&sealed, &other.public(), &agent).is_err());
        let forged = seal(&Reply::Keep, &agent.public(), &other);
        assert!(open(&forged, &driver.public(), &agent).is_err());
    }

    #[test]
    fn a_changed_or_cut_box_does_not_open() {
        let (driver, agent) = (SecretKey::generate(), SecretKey::generate());
        let sealed = seal(&Reply::Keep, &agent.public(), &driver);
        for at in 0..sealed.len() {
            let mut changed = sealed.clone();
            changed[at] ^= 1;
            assert!(open(&changed, &driver.public(), &agent).is_err(), "{at}");
        }
        for len in 0..sealed.len() {
            assert!(
                open(&sealed[..len], &driver.public(), &agent).is_err(),
                "{len}"
            );
        }
    }

    #[test]
    fn a_file_prints_no_data_and_a_secret_key_prints_no_key() {
        let printed = format!("{:?}", Reply::Run(manifest()));
        assert!(printed.contains("auth.json"), "{printed}");
        assert!(!printed.contains("a token"), "{printed}");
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
