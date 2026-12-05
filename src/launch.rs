// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The launch endpoint: where a launcher inside an actor fetches the bundle
//! the gateway minted for its sandbox. The actor proves who it is with the
//! actor JWT that atenet-egress puts on the request; the driver verifies it
//! against the IdP's published keys and answers with that actor's bundle
//! when it is newer than the generation the launcher already has, or 204
//! after a long poll.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};

const LONG_POLL: Duration = Duration::from_secs(20);

/// What a sandbox needs to start or to take new credentials: the files for
/// each container and where the gateway is. Every generation restarts the
/// supervisor and the sandbox, a resume included: the sandbox keeps its
/// first identity in memory and takes no later generation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Bundle {
    pub generation: String,
    pub epoch: u64,
    pub gateway: Gateway,
    /// What the supervisor is told it serves, and how loud it is.
    pub sandbox_id: String,
    pub sandbox_name: String,
    /// The incarnation this bundle is for; a token for another gets 403.
    pub actor_uid: String,
    pub log_level: String,
    /// File name to contents for the supervisor container.
    pub supervisor: BTreeMap<String, String>,
    /// File name to contents for the sandbox container.
    pub sandbox: BTreeMap<String, String>,
    /// `OPENSHELL_MAIN_PROCESS_SPEC` for the supervisor, when the spec names
    /// a command.
    pub main_process_spec: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Gateway {
    pub endpoint: String,
    pub tls_ca_pem: Option<String>,
    pub tls_server_name: Option<String>,
}

/// Bundles by actor name, kept on disk under `dir` so a driver restart
/// loses none. An empty `<name>.stopped` next to a bundle marks an actor
/// the gateway stopped.
pub struct BundleStore {
    dir: PathBuf,
    bundles: Mutex<HashMap<String, Bundle>>,
    stopped: HashSet<String>,
    changed: watch::Sender<u64>,
}

impl BundleStore {
    pub fn open(dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let mut bundles = HashMap::new();
        let mut stopped = HashSet::new();
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(name) = file_name.strip_suffix(".stopped") {
                stopped.insert(name.to_string());
                continue;
            }
            let Some(name) = file_name.strip_suffix(".json") else {
                continue;
            };
            let bundle: Bundle = serde_json::from_slice(&std::fs::read(&path)?).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}: {e}", path.display()),
                )
            })?;
            bundles.insert(name.to_string(), bundle);
        }
        Ok(Self {
            dir,
            bundles: Mutex::new(bundles),
            stopped,
            changed: watch::Sender::new(0),
        })
    }

    /// The actors with a `.stopped` marker when the store was opened.
    #[must_use]
    pub fn stopped(&self) -> &HashSet<String> {
        &self.stopped
    }

    /// Create or remove the actor's `.stopped` marker.
    pub fn set_stopped(&self, name: &str, stopped: bool) -> std::io::Result<()> {
        let path = self.dir.join(format!("{name}.stopped"));
        if stopped {
            std::fs::write(path, b"")
        } else {
            remove_if_present(&path)
        }
    }

    pub async fn put(&self, name: &str, bundle: Bundle) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let path = self.dir.join(format!("{name}.json"));
        let tmp = self.dir.join(format!("{name}.json.tmp"));
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?
            .write_all(&serde_json::to_vec(&bundle)?)?;
        std::fs::rename(&tmp, &path)?;
        self.bundles.lock().await.insert(name.to_string(), bundle);
        self.changed.send_modify(|v| *v += 1);
        Ok(())
    }

    pub async fn get(&self, name: &str) -> Option<Bundle> {
        self.bundles.lock().await.get(name).cloned()
    }

    /// The gateway's sandbox name for each actor that has a bundle.
    pub async fn names(&self) -> HashMap<String, String> {
        self.bundles
            .lock()
            .await
            .iter()
            .map(|(actor, bundle)| (actor.clone(), bundle.sandbox_name.clone()))
            .collect()
    }

    pub async fn remove(&self, name: &str) -> std::io::Result<()> {
        self.bundles.lock().await.remove(name);
        remove_if_present(&self.dir.join(format!("{name}.json")))
    }
}

fn remove_if_present(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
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
    pub async fn verify(&self, token: &str) -> Result<(String, String), String> {
        let header = jsonwebtoken::decode_header(token).map_err(|e| e.to_string())?;
        if !matches!(header.alg, Algorithm::ES256 | Algorithm::RS256) {
            return Err(format!("algorithm {:?} is not accepted", header.alg));
        }
        let kid = header.kid.ok_or("token has no kid")?;
        let key = match self.key(&kid, false).await? {
            Some(key) => key,
            None => self
                .key(&kid, true)
                .await?
                .ok_or_else(|| format!("unknown key {kid}"))?,
        };
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.audience]);
        // jsonwebtoken checks the two only in a token that carries them.
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        let claims = jsonwebtoken::decode::<Claims>(token, &key, &validation)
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

    async fn key(&self, kid: &str, refresh: bool) -> Result<Option<DecodingKey>, String> {
        let mut keys = self.keys.lock().await;
        let age = keys.as_ref().map(|(_, fetched)| fetched.elapsed());
        let stale = age.is_none_or(|age| age >= JWKS_REFRESH_INTERVAL);
        let expired = age.is_some_and(|age| age >= JWKS_MAX_AGE);
        if keys.is_none() || expired || (refresh && stale) {
            let set: JwkSet = self
                .http
                .get(&self.jwks_url)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|e| format!("{}: {e}", self.jwks_url))?
                .json()
                .await
                .map_err(|e| format!("{}: {e}", self.jwks_url))?;
            *keys = Some((set, Instant::now()));
        }
        let Some(jwk) = keys.as_ref().and_then(|(set, _)| set.find(kid)) else {
            return Ok(None);
        };
        DecodingKey::from_jwk(jwk)
            .map(Some)
            .map_err(|e| e.to_string())
    }
}

pub struct LaunchService {
    pub atespace: String,
    pub store: Arc<BundleStore>,
    pub verifier: ActorJwtVerifier,
}

#[derive(Deserialize)]
struct LaunchQuery {
    generation: Option<String>,
}

pub fn router(service: Arc<LaunchService>) -> Router {
    Router::new()
        .route("/v1/launch/{atespace}/{name}", get(launch))
        .with_state(service)
}

async fn launch(
    State(svc): State<Arc<LaunchService>>,
    Path((atespace, name)): Path<(String, String)>,
    Query(query): Query<LaunchQuery>,
    headers: HeaderMap,
) -> Response {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let Some(token) = token else {
        tracing::warn!(%atespace, %name, "launch request without a bearer token");
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let (actor, uid) = match svc.verifier.verify(token).await {
        Ok(verified) => verified,
        Err(err) => {
            tracing::warn!(%atespace, %name, %err, "launch request refused");
            return StatusCode::UNAUTHORIZED.into_response();
        }
    };
    if atespace != svc.atespace || actor != format!("{atespace}/{name}") {
        tracing::warn!(%atespace, %name, %actor, "launch request for another actor");
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut changes = svc.store.changed.subscribe();
    let deadline = tokio::time::Instant::now() + LONG_POLL;
    loop {
        if let Some(bundle) = svc.store.get(&name).await {
            if bundle.actor_uid != uid {
                tracing::warn!(%name, "launch request from another incarnation of the actor");
                return StatusCode::FORBIDDEN.into_response();
            }
            if query.generation.as_deref() != Some(bundle.generation.as_str()) {
                tracing::info!(%name, generation = %bundle.generation, "bundle handed out");
                return Json(bundle).into_response();
            }
        }
        tokio::select! {
            _ = changes.changed() => {}
            () = tokio::time::sleep_until(deadline) => return StatusCode::NO_CONTENT.into_response(),
        }
    }
}

/// A bundle for tests.
#[cfg(test)]
pub(crate) fn test_bundle() -> Bundle {
    tests::bundle("g1")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::body::Body;
    use axum::http::Request;
    use jsonwebtoken::jwk::Jwk;
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;

    const ISSUER: &str = "https://idp.test";
    const AUDIENCE: &str = "openshell-driver";

    /// A JWKS endpoint with one ES256 key, `k1`, and that key.
    struct Idp {
        key: EncodingKey,
        jwks_url: String,
        fetches: Arc<AtomicUsize>,
    }

    fn new_key() -> EncodingKey {
        let pem = rcgen::KeyPair::generate().unwrap().serialize_pem();
        EncodingKey::from_ec_pem(pem.as_bytes()).unwrap()
    }

    fn sign(key: &EncodingKey, kid: &str, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(kid.to_string());
        jsonwebtoken::encode(&header, claims, key).unwrap()
    }

    /// The claims of actor `ws/alice`, uid `u1`: the actor of `bundle()`.
    fn claims() -> Value {
        json!({
            "iss": ISSUER,
            "aud": [AUDIENCE],
            "exp": jsonwebtoken::get_current_timestamp() + 600,
            "sub": "actor/ws/alice",
            "actor.ate.dev": {"actorUID": "u1"},
        })
    }

    fn with(claim: &str, value: Value) -> Value {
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
        async fn start() -> Self {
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

        /// The JWKS URL is plain HTTP, so the CA is parsed and not used.
        fn verifier(&self) -> ActorJwtVerifier {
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

        fn token(&self, claims: &Value) -> String {
            sign(&self.key, "k1", claims)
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
            assert!(err.contains(refusal), "{refusal}: {err}");
        }
        // One key set served every token. The unknown key fetched no second
        // one: the first is newer than JWKS_REFRESH_INTERVAL.
        assert_eq!(idp.fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn launch_answers_only_the_actor_of_the_bundle_and_waits_for_a_new_generation() {
        let idp = Idp::start().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(BundleStore::open(dir.path().to_path_buf()).unwrap());
        store.put("alice", bundle("g1")).await.unwrap();
        let app = router(Arc::new(LaunchService {
            atespace: "ws".to_string(),
            store: store.clone(),
            verifier: idp.verifier(),
        }));
        let get = |path: &str, token: Option<&str>| {
            let mut request = Request::builder().uri(path);
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            app.clone().oneshot(request.body(Body::empty()).unwrap())
        };
        let alice = idp.token(&claims());

        for (path, token, status) in [
            ("/v1/launch/ws/alice", None, StatusCode::UNAUTHORIZED),
            (
                "/v1/launch/ws/alice",
                Some("not.a.token".to_string()),
                StatusCode::UNAUTHORIZED,
            ),
            (
                "/v1/launch/ws/bob",
                Some(alice.clone()),
                StatusCode::FORBIDDEN,
            ),
            (
                "/v1/launch/other/alice",
                Some(idp.token(&with("sub", json!("actor/other/alice")))),
                StatusCode::FORBIDDEN,
            ),
            (
                "/v1/launch/ws/alice",
                Some(idp.token(&with("actor.ate.dev", json!({"actorUID": "u2"})))),
                StatusCode::FORBIDDEN,
            ),
        ] {
            let response = get(path, token.as_deref()).await.unwrap();
            assert_eq!(response.status(), status, "{path}");
        }

        for path in ["/v1/launch/ws/alice", "/v1/launch/ws/alice?generation=g0"] {
            let response = get(path, Some(&alice)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Bundle>(&body).unwrap(),
                bundle("g1")
            );
        }

        // The key set is in the verifier, so nothing below uses a socket.
        tokio::time::pause();
        let same = "/v1/launch/ws/alice?generation=g1";
        let started = tokio::time::Instant::now();
        let response = get(same, Some(&alice)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let waited = started.elapsed();
        assert!(
            waited >= LONG_POLL && waited < LONG_POLL + Duration::from_secs(1),
            "{waited:?}"
        );

        let waiting = tokio::spawn(get(same, Some(&alice)));
        tokio::time::sleep(Duration::from_secs(1)).await;
        store.put("alice", bundle("g2")).await.unwrap();
        let response = waiting.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(started.elapsed() < LONG_POLL * 2);
    }

    pub(super) fn bundle(generation: &str) -> Bundle {
        Bundle {
            generation: generation.to_string(),
            epoch: 1,
            gateway: Gateway::default(),
            sandbox_id: "alice".to_string(),
            sandbox_name: "alice".to_string(),
            actor_uid: "u1".to_string(),
            log_level: "info".to_string(),
            supervisor: BTreeMap::from([("auth.json".to_string(), "{}".to_string())]),
            sandbox: BTreeMap::new(),
            main_process_spec: None,
        }
    }

    #[tokio::test]
    async fn store_keeps_bundles_across_reopen_with_private_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = BundleStore::open(dir.path().to_path_buf()).unwrap();
        store.put("alice", bundle("g1")).await.unwrap();
        let mode = std::fs::metadata(dir.path().join("alice.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(store);
        let store = BundleStore::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(store.get("alice").await, Some(bundle("g1")));
        store.remove("alice").await.unwrap();
        store.remove("alice").await.unwrap();
        assert_eq!(store.get("alice").await, None);
    }

    #[test]
    fn store_keeps_stopped_marks_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = BundleStore::open(dir.path().to_path_buf()).unwrap();
        store.set_stopped("alice", true).unwrap();
        drop(store);
        let store = BundleStore::open(dir.path().to_path_buf()).unwrap();
        assert_eq!(store.stopped(), &HashSet::from(["alice".to_string()]));
        store.set_stopped("alice", false).unwrap();
        store.set_stopped("alice", false).unwrap();
        drop(store);
        let store = BundleStore::open(dir.path().to_path_buf()).unwrap();
        assert!(store.stopped().is_empty());
    }
}
