// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The launch endpoint: where a launcher inside an actor fetches the bundle
//! the gateway minted for its sandbox. The actor proves who it is with the
//! actor JWT that atenet-egress puts on the request; the driver verifies it
//! against the IdP's published keys and answers with that actor's bundle
//! when it is newer than the generation the launcher already has, or 204
//! after a long poll.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use tokio::sync::{Mutex, watch};

use crate::bundle::Bundle;
use crate::jwt::ActorJwtVerifier;

const LONG_POLL: Duration = Duration::from_secs(20);

/// Bundles by actor name, kept on disk under `dir` so a driver restart
/// loses none.
pub struct BundleStore {
    dir: PathBuf,
    bundles: Mutex<HashMap<String, Bundle>>,
    changed: watch::Sender<u64>,
}

impl BundleStore {
    pub fn open(dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let mut bundles = HashMap::new();
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            let Some(name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
            else {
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
            changed: watch::Sender::new(0),
        })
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

    pub async fn remove(&self, name: &str) -> std::io::Result<()> {
        self.bundles.lock().await.remove(name);
        remove_if_present(&self.dir.join(format!("{name}.json")))
    }

    /// Remove every bundle whose actor is not in `live`; the actors removed.
    pub async fn sweep(&self, live: &HashSet<String>) -> std::io::Result<Vec<String>> {
        let mut bundles = self.bundles.lock().await;
        let gone: Vec<String> = bundles
            .keys()
            .filter(|actor| !live.contains(*actor))
            .cloned()
            .collect();
        for actor in &gone {
            remove_if_present(&self.dir.join(format!("{actor}.json")))?;
            bundles.remove(actor);
        }
        Ok(gone)
    }
}

fn remove_if_present(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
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

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;
    use crate::jwt::tests::{Idp, claims, with};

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

    fn bundle(generation: &str) -> Bundle {
        Bundle {
            generation: generation.to_string(),
            epoch: 1,
            gateway: crate::bundle::Gateway::default(),
            sandbox_id: "alice".to_string(),
            sandbox_name: "alice".to_string(),
            actor_uid: "u1".to_string(),
            log_level: "info".to_string(),
            supervisor: [("auth.json".to_string(), "{}".to_string())].into(),
            sandbox: Default::default(),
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

    #[tokio::test]
    async fn store_sweep_removes_the_bundles_of_missing_actors() {
        let dir = tempfile::tempdir().unwrap();
        let store = BundleStore::open(dir.path().to_path_buf()).unwrap();
        for actor in ["kept", "gone"] {
            store.put(actor, bundle("g1")).await.unwrap();
        }
        let live = HashSet::from(["kept".to_string()]);
        assert_eq!(store.sweep(&live).await.unwrap(), ["gone"]);
        let store = BundleStore::open(dir.path().to_path_buf()).unwrap();
        assert!(store.get("kept").await.is_some() && store.get("gone").await.is_none());
    }
}
