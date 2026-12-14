// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Who sends a request: the actor that a Substrate actor JWT names. The
//! keys are the ones that the IdP publishes.

use std::time::{Duration, Instant};

use jsonwebtoken::jwk::{Jwk, JwkSet};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use tokio::sync::Mutex;

#[derive(Deserialize)]
struct Claims {
    sub: String,
    #[serde(rename = "actor.ate.dev")]
    actor: Option<ActorClaims>,
}

#[derive(Deserialize)]
struct ActorClaims {
    #[serde(rename = "actorUID")]
    actor_uid: String,
}

/// A token whose header names an accepted algorithm and a key. Nothing in
/// it is verified yet.
struct Token<'a> {
    token: &'a str,
    algorithm: Algorithm,
    key_id: String,
}

impl<'a> Token<'a> {
    fn parse(token: &'a str) -> Result<Self, String> {
        let header = jsonwebtoken::decode_header(token).map_err(|e| e.to_string())?;
        if !matches!(header.alg, Algorithm::ES256 | Algorithm::RS256) {
            return Err(format!("algorithm {:?} is not accepted", header.alg));
        }
        Ok(Self {
            token,
            algorithm: header.alg,
            key_id: header.kid.ok_or("token has no kid")?,
        })
    }

    /// The id of the key that signed the token.
    fn key_id(&self) -> &str {
        &self.key_id
    }

    /// The actor the token names, as `atespace/name`, and its uid.
    fn verify(&self, key: &Jwk, issuer: &str, audience: &str) -> Result<(String, String), String> {
        let key = DecodingKey::from_jwk(key).map_err(|e| e.to_string())?;
        let mut validation = Validation::new(self.algorithm);
        validation.set_issuer(&[issuer]);
        validation.set_audience(&[audience]);
        // jsonwebtoken checks the two only in a token that carries them.
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        let claims = jsonwebtoken::decode::<Claims>(self.token, &key, &validation)
            .map_err(|e| e.to_string())?
            .claims;
        let actor = claims
            .sub
            .strip_prefix("actor/")
            .map(str::to_string)
            .ok_or_else(|| format!("subject {} is not an actor", claims.sub))?;
        let uid = claims
            .actor
            .map(|a| a.actor_uid)
            .filter(|uid| !uid.is_empty())
            .ok_or("token names no actor uid")?;
        Ok((actor, uid))
    }
}

/// Why a token gave no actor.
#[derive(Debug, PartialEq)]
pub enum Error {
    /// The token fails the check.
    Token(String),
    /// The driver could not fetch the keys of the IdP.
    Keys(String),
}

/// Verifies Substrate actor JWTs against the IdP's published keys.
pub struct ActorJwtVerifier {
    issuer: String,
    audience: String,
    jwks_url: String,
    http: reqwest::Client,
    keys: Mutex<Option<(JwkSet, Instant)>>,
}

/// An unknown key id refetches the JWKS, at most this often.
const JWKS_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
/// A key set older than this is fetched again before use, so a key the IdP
/// removed stops verifying within this long.
const JWKS_MAX_AGE: Duration = Duration::from_secs(300);

impl ActorJwtVerifier {
    /// `ca_pem` signs the IdP's certificate; the client trusts nothing else.
    pub fn new(
        issuer: String,
        audience: String,
        jwks_url: String,
        ca_pem: &[u8],
    ) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .use_rustls_tls()
            // A build with reqwest's root features adds the host's roots.
            .tls_built_in_root_certs(false)
            .timeout(Duration::from_secs(10))
            .add_root_certificate(
                reqwest::Certificate::from_pem(ca_pem).map_err(|e| e.to_string())?,
            )
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            issuer,
            audience,
            jwks_url,
            http,
            keys: Mutex::new(None),
        })
    }

    /// The actor the token names, as `atespace/name`, and its uid.
    pub async fn verify(&self, token: &str) -> Result<(String, String), Error> {
        let token = Token::parse(token).map_err(Error::Token)?;
        let key = match self.key(token.key_id(), false).await? {
            Some(key) => key,
            None => self
                .key(token.key_id(), true)
                .await?
                .ok_or_else(|| Error::Token(format!("unknown key {}", token.key_id())))?,
        };
        token
            .verify(&key, &self.issuer, &self.audience)
            .map_err(Error::Token)
    }

    async fn key(&self, kid: &str, refresh: bool) -> Result<Option<Jwk>, Error> {
        let mut keys = self.keys.lock().await;
        let age = keys.as_ref().map(|(_, fetched)| fetched.elapsed());
        let stale = age.is_none_or(|age| age >= JWKS_REFRESH_INTERVAL);
        let expired = age.is_some_and(|age| age >= JWKS_MAX_AGE);
        if keys.is_none() || expired || (refresh && stale) {
            let failed = |e: reqwest::Error| Error::Keys(format!("{}: {e}", self.jwks_url));
            let set: JwkSet = self
                .http
                .get(&self.jwks_url)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(failed)?
                .json()
                .await
                .map_err(failed)?;
            *keys = Some((set, Instant::now()));
        }
        Ok(keys.as_ref().and_then(|(set, _)| set.find(kid)).cloned())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::routing::get;
    use axum::{Json, Router};
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::{Value, json};

    use super::*;

    const ISSUER: &str = "https://idp.test";
    const AUDIENCE: &str = "openshell-driver";

    /// A JWKS endpoint with one ES256 key, `k1`, and that key.
    pub(crate) struct Idp {
        key: EncodingKey,
        jwks_url: String,
        fetches: Arc<AtomicUsize>,
    }

    fn new_key() -> EncodingKey {
        let pem = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .unwrap()
            .serialize_pem();
        EncodingKey::from_ec_pem(pem.as_bytes()).unwrap()
    }

    fn sign(key: &EncodingKey, kid: &str, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(kid.to_string());
        jsonwebtoken::encode(&header, claims, key).unwrap()
    }

    /// The claims of actor `ws/alice`, uid `u1`.
    pub(crate) fn claims() -> Value {
        json!({
            "iss": ISSUER,
            "aud": [AUDIENCE],
            "exp": jsonwebtoken::get_current_timestamp() + 600,
            "sub": "actor/ws/alice",
            "actor.ate.dev": {"actorUID": "u1"},
        })
    }

    pub(crate) fn with(claim: &str, value: Value) -> Value {
        let mut claims = claims();
        claims[claim] = value;
        claims
    }

    fn without(claim: &str) -> Value {
        let mut claims = claims();
        claims.as_object_mut().unwrap().remove(claim);
        claims
    }

    impl Idp {
        pub(crate) async fn start() -> Self {
            let key = new_key();
            let mut jwk = Jwk::from_encoding_key(&key, Algorithm::ES256).unwrap();
            jwk.common.key_id = Some("k1".to_string());
            let set = JwkSet { keys: vec![jwk] };
            let fetches = Arc::new(AtomicUsize::new(0));
            let counter = fetches.clone();
            let app = Router::new().route(
                "/jwks",
                get(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let set = set.clone();
                    async move { Json(set) }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let jwks_url = format!("http://{}/jwks", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                key,
                jwks_url,
                fetches,
            }
        }

        /// The IdP with no key set at its JWKS URL.
        pub(crate) fn down(mut self) -> Self {
            self.jwks_url.push_str("/gone");
            self
        }

        /// The JWKS URL is plain HTTP, so the CA is parsed and not used.
        pub(crate) fn verifier(&self) -> ActorJwtVerifier {
            let ca = rcgen::generate_simple_self_signed(vec!["idp.test".to_string()])
                .unwrap()
                .cert
                .pem();
            ActorJwtVerifier::new(
                ISSUER.to_string(),
                AUDIENCE.to_string(),
                self.jwks_url.clone(),
                ca.as_bytes(),
            )
            .unwrap()
        }

        pub(crate) fn token(&self, claims: &Value) -> String {
            self.token_of_key("k1", claims)
        }

        /// A token that names another key of the IdP than `k1`.
        pub(crate) fn token_of_key(&self, kid: &str, claims: &Value) -> String {
            sign(&self.key, kid, claims)
        }
    }

    #[tokio::test]
    async fn verifier_takes_the_idps_token_for_an_actor_and_refuses_every_other() {
        let idp = Idp::start().await;
        let verifier = idp.verifier();
        assert_eq!(
            verifier.verify(&idp.token(&claims())).await,
            Ok(("ws/alice".to_string(), "u1".to_string()))
        );

        let mut hs256 = Header::new(Algorithm::HS256);
        hs256.kid = Some("k1".to_string());
        let hs256 =
            jsonwebtoken::encode(&hs256, &claims(), &EncodingKey::from_secret(b"secret")).unwrap();
        let no_kid =
            jsonwebtoken::encode(&Header::new(Algorithm::ES256), &claims(), &idp.key).unwrap();
        let expired = jsonwebtoken::get_current_timestamp() - 600;
        for (token, refusal) in [
            (
                idp.token(&with("iss", json!("https://another.test"))),
                "InvalidIssuer",
            ),
            (idp.token(&without("iss")), "Missing required claim: iss"),
            (
                idp.token(&with("aud", json!(["another"]))),
                "InvalidAudience",
            ),
            (idp.token(&without("aud")), "Missing required claim: aud"),
            (idp.token(&with("exp", json!(expired))), "ExpiredSignature"),
            (
                idp.token(&with("sub", json!("system:serviceaccount:ws:alice"))),
                "is not an actor",
            ),
            (idp.token(&without("actor.ate.dev")), "names no actor uid"),
            (
                idp.token(&with("actor.ate.dev", json!({"actorUID": ""}))),
                "names no actor uid",
            ),
            (sign(&new_key(), "k1", &claims()), "InvalidSignature"),
            (sign(&idp.key, "k2", &claims()), "unknown key k2"),
            (hs256, "HS256 is not accepted"),
            (no_kid, "token has no kid"),
        ] {
            let err = verifier.verify(&token).await.unwrap_err();
            assert!(
                matches!(&err, Error::Token(text) if text.contains(refusal)),
                "{refusal}: {err:?}"
            );
        }
        // One key set served every token. The unknown key fetched no second
        // one: the first is newer than JWKS_REFRESH_INTERVAL.
        assert_eq!(idp.fetches.load(Ordering::SeqCst), 1);
    }

    /// A gateway that links the driver builds reqwest with the roots of the
    /// host, which SSL_CERT_FILE names. The variable is of a child process:
    /// this one has more threads, and they read the environment.
    #[tokio::test]
    async fn verifier_trusts_no_root_of_the_host() {
        const CHILD: &str = "VERIFIER_TEST_HOST_ROOTS";
        let Some(roots) = std::env::var_os(CHILD) else {
            let dir = tempfile::tempdir().unwrap();
            let roots = dir.path().join("roots.pem");
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "jwt::tests::verifier_trusts_no_root_of_the_host"])
                .env(CHILD, &roots)
                .env("SSL_CERT_FILE", &roots)
                .output()
                .unwrap();
            let output = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && output.contains("1 passed"),
                "{output}"
            );
            return;
        };
        let app = Router::new().route("/jwks", get(|| async { Json(JwkSet { keys: vec![] }) }));
        let (port, certificate) = crate::endpoint::tests::serve(app, "localhost").await;
        std::fs::write(roots, &certificate).unwrap();
        let verifier = |ca: &str| {
            let url = format!("https://localhost:{port}/jwks");
            ActorJwtVerifier::new(ISSUER.to_string(), AUDIENCE.to_string(), url, ca.as_bytes())
                .unwrap()
        };
        // The key set comes to a verifier with the CA of the server.
        let keys = verifier(&certificate).key("k1", false).await;
        assert!(matches!(keys, Ok(None)), "{keys:?}");
        let another = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .unwrap()
            .cert
            .pem();
        let keys = verifier(&another).key("k1", false).await;
        assert!(matches!(keys, Err(Error::Keys(_))), "{keys:?}");
    }
}
