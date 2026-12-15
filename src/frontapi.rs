// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! What the front of the supervisor pool asks the driver, over TLS with the
//! client certificate of the front. The front has the connection
//! of a sandbox, which names a route and shows a client certificate, and
//! the driver says which member of the pool gets it (`/v1/admit`). The
//! front then asks, for the routes that it has in use (an open in progress
//! or a pair), which of them are over (`/v1/terms`). No answer names more
//! of the pool than one address, one term and a name of the owner.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use openshell_sandbox_backend::runtime_routed::validate_route_handle;
use serde::{Deserialize, Serialize};
use tokio_rustls::rustls::client::danger::HandshakeSignatureValid;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, UnixTime};
use tokio_rustls::rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tokio_rustls::rustls::server::{NoServerSessionStorage, WebPkiClientVerifier};
use tokio_rustls::rustls::version::TLS13;
use tokio_rustls::rustls::{
    self, CertificateError, DigitallySignedStruct, DistinguishedName, RootCertStore, ServerConfig,
    SignatureScheme,
};
use x509_parser::oid_registry::OID_X509_EXT_SUBJECT_ALT_NAME;
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::endpoint;
use crate::launches::Launches;
use crate::registry::{LaunchState, Unreadable};
use crate::supervision::owner_tag;

pub const ADMIT_PATH: &str = "/v1/admit";
pub const TERMS_PATH: &str = "/v1/terms";

/// The driver reads this many bytes of a request of the front.
const BODY_LIMIT: usize = 256 * 1024;

#[derive(Deserialize)]
struct Admit {
    route: String,
    /// SHA-256 of the DER client certificate of the connection, in
    /// hexadecimal digits.
    leaf_sha256: String,
}

#[derive(Serialize)]
struct Refused {
    reason: String,
}

/// The routes that the front has in use now: each one with an open in
/// progress or with a pair.
#[derive(Deserialize)]
struct Held {
    routes: Vec<String>,
}

/// Where the front sends the connections of a route.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Admitted {
    /// The runtime listener of the member that has the instance.
    pub address: String,
    /// The term of that member for the instance.
    pub epoch: u64,
    pub owner: String,
}

/// What the driver says about a route that the front has in use: one with
/// an open in progress or with a pair.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Term {
    /// The route of the current boot of an actor. `epoch` and `owner` are
    /// the ones of `Admitted`, when the pool names an owner now.
    Live {
        epoch: Option<u64>,
        owner: Option<String>,
    },
    /// No boot has the route, and none gets it again.
    Gone,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Terms {
    /// This process of the driver.
    pub boot: String,
    /// Grows with each answer of this process.
    pub revision: u64,
    pub routes: BTreeMap<String, Term>,
}

pub fn router(launches: Arc<Launches>) -> Router {
    Router::new()
        .route(ADMIT_PATH, post(admit))
        .route(TERMS_PATH, post(terms))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(launches)
}

async fn admit(State(launches): State<Arc<Launches>>, Json(admit): Json<Admit>) -> Response {
    match launches.admit(&admit.route, &admit.leaf_sha256) {
        Ok(admitted) => Json(admitted).into_response(),
        Err(reason) => (StatusCode::FORBIDDEN, Json(Refused { reason })).into_response(),
    }
}

async fn terms(State(launches): State<Arc<Launches>>, Json(held): Json<Held>) -> Response {
    match launches.terms(&held.routes) {
        Ok(terms) => Json(terms).into_response(),
        Err(Unreadable) => {
            tracing::error!("the driver cannot read its records: the front gets no terms");
            let reason = "the driver cannot read its records".to_string();
            (StatusCode::INTERNAL_SERVER_ERROR, Json(Refused { reason })).into_response()
        }
    }
}

impl Launches {
    /// Where the front sends a connection that names `route` and shows the
    /// client certificate with the hash `leaf_sha256`, or why it gets none.
    pub fn admit(&self, route: &str, leaf_sha256: &str) -> Result<Admitted, String> {
        // The sandbox names the route: it goes to the log as a route only.
        let named = if validate_route_handle(route).is_ok() {
            route
        } else {
            "(no route)"
        };
        let admitted = self.decide(route, leaf_sha256);
        match &admitted {
            Ok(admitted) => tracing::debug!(route = %named, owner = %admitted.owner, "admit"),
            Err(reason) => tracing::info!(route = %named, reason = %reason, "admit refused"),
        }
        admitted
    }

    fn decide(&self, route: &str, leaf_sha256: &str) -> Result<Admitted, String> {
        validate_route_handle(route).map_err(|_| "the route is no route handle")?;
        let (_, launch) = self
            .registry
            .by_route(route)
            .map_err(|Unreadable| "the driver cannot read its records")?
            .ok_or("unknown route")?;
        if launch.state != LaunchState::Launched {
            return Err(format!("the launch is {}", launch.state.name()));
        }
        if launch.leaf_sha256 != leaf_sha256 {
            return Err("another client certificate".to_string());
        }
        let view = self.supervision.controller().pool_view();
        let view = view.ok_or("the pool view is not loaded")?;
        if !view.desired.contains(route) {
            return Err("the route is not desired".to_string());
        }
        if view.expired.contains(route) {
            return Err("the route is expired".to_string());
        }
        let owner = view.owners.get(route).ok_or("the route has no owner")?;
        let member = view
            .members
            .iter()
            .find(|m| m.member_id == owner.member_id && m.process_id == owner.process_id)
            .ok_or("the owner is not a member")?;
        if member.leaving {
            return Err("the owner is leaving".to_string());
        }
        Ok(Admitted {
            address: member.runtime_address.clone(),
            epoch: owner.auth_epoch,
            owner: owner_tag(owner),
        })
    }

    /// What the driver says about each of `routes`. The route of a boot
    /// whose stop is under way is live with no owner: the front keeps its
    /// connections until the actor stopped. An error when the registry does
    /// not say what it holds: the driver then calls no route gone.
    pub fn terms(&self, routes: &[String]) -> Result<Terms, Unreadable> {
        let view = self.supervision.controller().pool_view();
        let mut terms = BTreeMap::new();
        for route in routes {
            let launch = self.registry.by_route(route)?;
            let term = match launch.map(|(_, launch)| launch.state) {
                Some(LaunchState::Launched) => {
                    let owner = view.as_ref().and_then(|view| view.owners.get(route));
                    Term::Live {
                        epoch: owner.map(|owner| owner.auth_epoch),
                        owner: owner.map(owner_tag),
                    }
                }
                Some(LaunchState::Stopping) => Term::Live {
                    epoch: None,
                    owner: None,
                },
                _ => Term::Gone,
            };
            terms.insert(route.clone(), term);
        }
        Ok(Terms {
            boot: self.boot.clone(),
            revision: self.revision.fetch_add(1, Ordering::Relaxed) + 1,
            routes: terms,
        })
    }
}

/// The DER of the element with the identifier `tag` and `content`, which
/// is shorter than 65536 bytes.
fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let [.., high, low] = content.len().to_be_bytes();
    let mut der = match content.len() {
        ..0x80 => vec![tag, low],
        0x80..0x100 => vec![tag, 0x81, low],
        _ => vec![tag, 0x82, high, low],
    };
    der.extend_from_slice(content);
    der
}

/// The DER of a subjectAltName that holds one name only, the DNS name
/// `name`.
fn subject_alt_name(name: &str) -> Vec<u8> {
    // GeneralNames is a SEQUENCE, and a dNSName has the tag [2].
    der(0x30, &der(0x82, name.as_bytes()))
}

/// Whether the subjectAltName of `certificate` is `only_name`, byte for
/// byte. `only_name` is the DER of one name ([`subject_alt_name`]), so the
/// certificate holds that name only. Nothing reads a wildcard: a `*` is a
/// byte of the name. The same name in another encoding does not pass, and
/// the subject is no name.
fn has_only_name(certificate: &[u8], only_name: &[u8]) -> bool {
    let Ok((_, certificate)) = X509Certificate::from_der(certificate) else {
        return false;
    };
    let names = certificate.get_extension_unique(&OID_X509_EXT_SUBJECT_ALT_NAME);
    matches!(names, Ok(Some(names)) if names.value == only_name)
}

/// The check of a client of the API: `chain` verifies the certificate, and
/// then the certificate has the name of the front. A root of `chain` can
/// sign for an agent too: the driver signs no name into the certificate of
/// an agent.
#[derive(Debug)]
struct FrontOnly {
    chain: Arc<dyn ClientCertVerifier>,
    /// The subjectAltName of the certificate of the front, in DER: it holds
    /// one name only.
    only_name: Vec<u8>,
}

impl ClientCertVerifier for FrontOnly {
    fn offer_client_auth(&self) -> bool {
        self.chain.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.chain.client_auth_mandatory()
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.chain.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let verified = self
            .chain
            .verify_client_cert(end_entity, intermediates, now)?;
        // The client proves the key of `end_entity` only, and `intermediates`
        // can hold a certificate that no path to a root uses: a name of
        // `intermediates` is no name of the client.
        if !has_only_name(end_entity, &self.only_name) {
            // The alert `access_denied`: the certificate is valid.
            return Err(CertificateError::ApplicationVerificationFailure.into());
        }
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.chain.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.chain.requires_raw_public_keys()
    }
}

/// The TLS of the listener, which is TLS 1.3: the certificate chain and the
/// key of the endpoint of the agents, which name `host`, and the client
/// certificate of the front: one of `client_roots` signed it, and its only
/// name is `client_name`, byte for byte. No connection goes on without it:
/// each handshake is a full one.
/// `client_name` is a DNS name in lower case: [`crate::config::parse`]
/// checks its form, and this function does not.
pub fn tls(
    chain: &[u8],
    key: &[u8],
    host: &str,
    client_roots: &[u8],
    client_name: &str,
) -> Result<Arc<ServerConfig>, String> {
    let (chain, key) = endpoint::identity(chain, key, host)?;
    let mut roots = RootCertStore::empty();
    for root in CertificateDer::pem_slice_iter(client_roots) {
        let root = root.map_err(|e| format!("the CA of the clients: {e}"))?;
        roots
            .add(root)
            .map_err(|e| format!("the CA of the clients: {e}"))?;
    }
    let provider = Arc::new(aws_lc_rs::default_provider());
    let chain_verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|e| format!("the CA of the clients: {e}"))?;
    let verifier = FrontOnly {
        chain: chain_verifier,
        only_name: subject_alt_name(client_name),
    };
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])
        .map_err(|e| e.to_string())?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(chain, key)
        .map_err(|e| format!("the certificate and the key: {e}"))?;
    // A resumed session runs no check of the client certificate, so the
    // listener keeps no session and sends no ticket.
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    // `axum::serve` speaks HTTP/1 here.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

#[cfg(test)]
pub(crate) mod tests {
    use axum::body::Body;
    use axum::http::{Request, header};
    use openshell_supervisor_control::PoolView;
    use rcgen::{CertificateParams, CustomExtension, ExtendedKeyUsagePurpose, KeyPair};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    use super::*;
    use crate::launches::tests::{pooled, running};
    use crate::leaf::tests::{ca, client_key};
    use crate::leaf::{self, Issuer};
    use crate::supervision::testing::ADDRESS;

    async fn post(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn the_front_gets_the_address_of_the_owner_or_a_reason() {
        let pooled = pooled();
        let app = router(pooled.launches.clone());
        let launched = pooled.launched("s1").await;
        let admit = json!({"route": launched.route, "leaf_sha256": launched.leaf_sha256});
        let (status, body) = post(&app, ADMIT_PATH, admit.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let owner = body["owner"].as_str().unwrap().to_string();
        assert_eq!(
            body,
            json!({"address": "10.0.0.7:5500", "epoch": 1, "owner": owner})
        );
        // A name of the process, and not the process.
        assert_eq!(owner.len(), 16);
        assert!(!body.to_string().contains("process-1"), "{body}");

        let other = json!({"route": launched.route, "leaf_sha256": "00"});
        assert_eq!(
            post(&app, ADMIT_PATH, other).await,
            (
                StatusCode::FORBIDDEN,
                json!({"reason": "another client certificate"})
            )
        );
        // A request with no route is no question.
        let (status, _) = post(&app, ADMIT_PATH, json!({"leaf_sha256": "00"})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // The stop of the sandbox began.
        let _stop = pooled.launches.stop("s1", "u1");
        assert_eq!(
            post(&app, ADMIT_PATH, admit).await,
            (
                StatusCode::FORBIDDEN,
                json!({"reason": "the launch is stopping"})
            )
        );
    }

    #[tokio::test]
    async fn the_front_gets_the_term_of_each_route_that_it_holds() {
        let pooled = pooled();
        let app = router(pooled.launches.clone());
        let (first, second) = (pooled.launched("s1").await, pooled.launched("s2").await);
        // The stop of `s2` ended.
        pooled.launches.retire("s2", "stop");
        let never = "rt-00000000000000000000000000000000";
        let held = json!({"routes": [first.route, second.route, never, "no route"]});
        let (status, body) = post(&app, TERMS_PATH, held.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let boot = body["boot"].as_str().unwrap().to_string();
        assert_eq!(boot.len(), 16);
        let owner = body["routes"][&first.route]["owner"].clone();
        assert_eq!(owner.as_str().unwrap().len(), 16);
        assert_eq!(
            body,
            json!({
                "boot": boot,
                "revision": 1,
                "routes": {
                    first.route.clone(): {"state": "live", "epoch": 1, "owner": owner},
                    second.route.clone(): {"state": "gone"},
                    never: {"state": "gone"},
                    "no route": {"state": "gone"},
                },
            })
        );

        // The same process, and a later answer.
        let (_, again) = post(&app, TERMS_PATH, json!({"routes": []})).await;
        assert_eq!(again, json!({"boot": boot, "revision": 2, "routes": {}}));
        // Another process of the driver has another name.
        let other = crate::launches::tests::pooled();
        let (_, of_other) = post(&router(other.launches.clone()), TERMS_PATH, held.clone()).await;
        assert_ne!(of_other["boot"], boot);
        assert_eq!(of_other["routes"][&first.route], json!({"state": "gone"}));

        // The pool names no owner: the route is live still.
        pooled.edit_view(|view| view.owners.clear());
        let (_, body) = post(&app, TERMS_PATH, json!({"routes": [first.route]})).await;
        assert_eq!(
            body["routes"][&first.route],
            json!({"state": "live", "epoch": null, "owner": null})
        );
        // A stop of the sandbox is under way: the front keeps the
        // connections of the route, with no owner to compare.
        pooled.edit_view(|view| *view = Default::default());
        let third = pooled.bound("s3", "x1").await;
        let stop = pooled.launches.stop("s3", "u1");
        let held = json!({"routes": [third.route]});
        let (_, body) = post(&app, TERMS_PATH, held.clone()).await;
        assert_eq!(
            body["routes"][&third.route],
            json!({"state": "live", "epoch": null, "owner": null})
        );
        // The actor did not stop: it runs the same boot.
        let runs = running("s3", "u1", "x1");
        stop.failed(Ok(&runs), "the suspend failed");
        let (_, body) = post(&app, TERMS_PATH, held.clone()).await;
        assert_eq!(body["routes"][&third.route]["epoch"], json!(1));
        // A launch that the pool did not take yet is no live route.
        let registry = &pooled.registry;
        let launched = [LaunchState::Launched];
        let moved = registry.move_launch("s3", &third.route, &launched, LaunchState::Launching);
        assert!(moved.unwrap().is_some());
        let (_, body) = post(&app, TERMS_PATH, held).await;
        assert_eq!(body["routes"][&third.route], json!({"state": "gone"}));
    }

    #[tokio::test]
    async fn the_front_gets_an_error_and_no_gone_route_when_the_registry_does_not_answer() {
        let pooled = pooled();
        let app = router(pooled.launches.clone());
        let launched = pooled.launched("s1").await;
        pooled.registry.poison();
        let held = json!({"routes": [launched.route]});
        let (status, body) = post(&app, TERMS_PATH, held).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body,
            json!({"reason": "the driver cannot read its records"})
        );
        let admit = json!({"route": launched.route, "leaf_sha256": launched.leaf_sha256});
        assert_eq!(
            post(&app, ADMIT_PATH, admit).await,
            (
                StatusCode::FORBIDDEN,
                json!({"reason": "the driver cannot read its records"})
            )
        );
    }

    #[tokio::test]
    async fn the_front_gets_the_member_of_a_route_of_the_current_boot_only() {
        let pooled = pooled();
        let launch = pooled.launched("s1").await;
        let admit = || pooled.launches.admit(&launch.route, &launch.leaf_sha256);
        let mut tag = Sha256::new();
        tag.update(b"member-1\0process-1");
        assert_eq!(
            admit(),
            Ok(Admitted {
                address: ADDRESS.to_string(),
                epoch: 1,
                owner: leaf::hex(&tag.finalize()[..8]),
            })
        );

        let refused = |route: &str, leaf: &str| pooled.launches.admit(route, leaf).unwrap_err();
        assert_eq!(
            refused("s1", &launch.leaf_sha256),
            "the route is no route handle"
        );
        assert_eq!(
            refused("rt-00000000000000000000000000000000", &launch.leaf_sha256),
            "unknown route"
        );
        assert_eq!(refused(&launch.route, "aa"), "another client certificate");
        assert_eq!(refused(&launch.route, ""), "another client certificate");
        // The certificate of another sandbox that runs.
        let other = pooled.launched("s2").await;
        for (route, leaf) in [
            (&launch.route, &other.leaf_sha256),
            (&other.route, &launch.leaf_sha256),
        ] {
            assert_eq!(refused(route, leaf), "another client certificate");
        }
        let admitted = pooled.launches.admit(&other.route, &other.leaf_sha256);
        assert!(admitted.is_ok(), "{admitted:?}");

        // What the pool says about the route.
        let view = pooled.supervision.controller().pool_view().unwrap();
        let route = launch.route.clone();
        type Edit = Box<dyn FnOnce(&mut PoolView)>;
        let edits: [(&str, Edit); 6] = [
            ("the route is not desired", {
                let route = route.clone();
                Box::new(move |view| {
                    view.desired.remove(&route);
                })
            }),
            ("the route is expired", {
                let route = route.clone();
                Box::new(move |view| {
                    view.expired.insert(route);
                })
            }),
            ("the route has no owner", {
                let route = route.clone();
                Box::new(move |view| {
                    view.owners.remove(&route);
                })
            }),
            (
                "the owner is not a member",
                Box::new(|view| view.members.clear()),
            ),
            (
                "the owner is not a member",
                Box::new(|view| view.members[0].process_id = "process-2".to_string()),
            ),
            (
                "the owner is leaving",
                Box::new(|view| view.members[0].leaving = true),
            ),
        ];
        for (reason, edit) in edits {
            pooled.edit_view(edit);
            assert_eq!(admit().unwrap_err(), reason);
            pooled.edit_view(|edited| *edited = view.clone());
            assert!(admit().is_ok(), "{reason}");
        }

        // Two members: the address is the one of the member that owns the
        // route, and the other member changes nothing.
        let first = admit().unwrap();
        pooled.edit_view(|edited| {
            let mut other = edited.members[0].clone();
            other.member_id = "member-2".to_string();
            other.process_id = "process-2".to_string();
            other.runtime_address = "10.0.0.8:5500".to_string();
            edited.members.insert(0, other);
        });
        assert_eq!(admit().as_ref(), Ok(&first));
        pooled.edit_view(|edited| {
            edited.members[1].leaving = true;
            let owner = edited.owners.get_mut(&route).unwrap();
            owner.member_id = "member-2".to_string();
            owner.process_id = "process-2".to_string();
        });
        assert_eq!(admit().unwrap().address, "10.0.0.8:5500");
        pooled.edit_view(|edited| *edited = view.clone());

        // The state of the launch.
        let registry = &pooled.registry;
        let to = |state| {
            let all = [
                LaunchState::Launching,
                LaunchState::Launched,
                LaunchState::Stopping,
                LaunchState::Retired,
            ];
            let moved = registry.move_launch("s1", &launch.route, &all, state);
            assert!(moved.unwrap().is_some());
        };
        for (state, reason) in [
            (LaunchState::Launching, "the launch is launching"),
            (LaunchState::Stopping, "the launch is stopping"),
            (LaunchState::Retired, "the launch is retired"),
        ] {
            to(state);
            assert_eq!(admit().unwrap_err(), reason);
        }
        to(LaunchState::Launched);
        assert!(admit().is_ok());

        // A gateway that did not list the records of its pool yet.
        let not_loaded = self::pooled();
        not_loaded.registry.put("s1", "alice").unwrap();
        not_loaded
            .registry
            .put_launch("s1", launch.clone())
            .unwrap();
        assert_eq!(
            not_loaded
                .launches
                .admit(&launch.route, &launch.leaf_sha256),
            Err("the pool view is not loaded".to_string())
        );

        registry.poison();
        assert_eq!(admit().unwrap_err(), "the driver cannot read its records");
    }

    /// The name of the front in its client certificate. It has three
    /// labels: a wildcard of webpki matches no shorter name.
    pub(crate) const FRONT: &str = "front.pool.test";

    /// A certificate for a TLS client with `names` in its subjectAltName:
    /// each one is a DNS name or an address.
    pub(crate) fn for_client(names: &[&str]) -> CertificateParams {
        let names: Vec<String> = names.iter().map(ToString::to_string).collect();
        let mut params = CertificateParams::new(names).unwrap();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params
    }

    /// `params` as a certificate of the CA `(certificate, key)`, and a new
    /// key of the certificate, both in PEM.
    pub(crate) fn signed(ca: &(String, String), params: CertificateParams) -> (String, String) {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let ca_key = KeyPair::from_pem(&ca.1).unwrap();
        let issuer = rcgen::Issuer::from_ca_cert_pem(&ca.0, ca_key).unwrap();
        let certificate = params.signed_by(&key, &issuer).unwrap();
        (certificate.pem(), key.serialize_pem())
    }

    /// The client certificate of the front, of the CA `ca`, and its key.
    pub(crate) fn front_of(ca: &(String, String)) -> (String, String) {
        signed(ca, for_client(&[FRONT]))
    }

    /// The client certificate that the driver signs for an agent with the
    /// CA `ca`, and the key of the agent.
    pub(crate) fn agent_of(ca: &(String, String)) -> (String, String) {
        let (key, spki) = client_key();
        let issuer = Issuer::new(&ca.0, &ca.1).unwrap();
        let leaf = issuer.sign(&leaf::spki_der(&spki).unwrap()).unwrap();
        (leaf.pem, key)
    }

    /// The identity of a TLS client that shows `certificates` and has
    /// `key`, both in PEM.
    pub(crate) fn identity((certificates, key): &(String, String)) -> reqwest::Identity {
        reqwest::Identity::from_pem(format!("{certificates}{key}").as_bytes()).unwrap()
    }

    #[tokio::test]
    async fn only_a_client_certificate_of_the_ca_of_the_front_reaches_the_api() {
        let pooled = pooled();
        let (launches, agents_ca) = (pooled.launches.clone(), pooled.agents_ca.clone());
        let front_ca = ca("front");
        let (certificate, key) = endpoint::tests::certificate("driver.test");
        let tls = tls(
            certificate.as_bytes(),
            key.as_bytes(),
            "driver.test",
            front_ca.0.as_bytes(),
            FRONT,
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let listener = endpoint::Listener::new(listener, tls).unwrap();
        tokio::spawn(async move { axum::serve(listener, router(launches)).await.unwrap() });

        let ask_with = async |identity: Option<reqwest::Identity>, tls13: bool| {
            let root = reqwest::Certificate::from_pem(certificate.as_bytes()).unwrap();
            let mut client = reqwest::Client::builder()
                .use_rustls_tls()
                .add_root_certificate(root)
                .resolve("driver.test", ([127, 0, 0, 1], port).into());
            if let Some(identity) = identity {
                client = client.identity(identity);
            }
            if !tls13 {
                client = client.max_tls_version(reqwest::tls::Version::TLS_1_2);
            }
            let url = format!("https://driver.test:{port}{ADMIT_PATH}");
            let body = json!({"route": "rt-00000000000000000000000000000000", "leaf_sha256": ""});
            let answer = client.build().unwrap().post(url).json(&body).send().await;
            match answer {
                Ok(answer) => Ok((answer.status(), answer.text().await.unwrap())),
                Err(err) => Err(err.to_string()),
            }
        };
        let ask = async |identity| ask_with(identity, true).await;
        let front = identity(&front_of(&front_ca));
        assert_eq!(
            ask(Some(front.clone())).await,
            Ok((
                StatusCode::FORBIDDEN,
                r#"{"reason":"unknown route"}"#.to_string()
            ))
        );
        // The certificate of an agent, which the driver itself signed, and
        // the name of the front from a CA with the name of the front's.
        for other in [agent_of(&agents_ca), front_of(&ca("front"))] {
            let refused = ask(Some(identity(&other))).await;
            assert!(refused.is_err(), "{refused:?}");
        }
        let refused = ask(None).await;
        assert!(refused.is_err(), "{refused:?}");
        // A certificate of the CA of the front for a server only, with the
        // name of the front.
        let mut server = for_client(&[FRONT]);
        server.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let refused = ask(Some(identity(&signed(&front_ca, server)))).await;
        assert!(refused.is_err(), "{refused:?}");
        // The listener speaks TLS 1.3 only.
        let refused = ask_with(Some(front), false).await;
        assert!(refused.is_err(), "{refused:?}");
    }

    #[test]
    fn the_certificate_of_an_agent_has_no_name() {
        let (certificate, _) = agent_of(&ca("agents"));
        let certificate = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
        let (_, parsed) = X509Certificate::from_der(&certificate).unwrap();
        assert!(parsed.subject_alternative_name().unwrap().is_none());
        // Its subject is no name, and bytes that are no certificate have
        // none.
        let subject = subject_alt_name("openshell-substrate-agent");
        assert!(!has_only_name(&certificate, &subject));
        assert!(!has_only_name(b"no certificate", &subject_alt_name(FRONT)));
    }

    #[test]
    fn a_certificate_with_two_lists_of_names_has_no_name() {
        let only_name = subject_alt_name(FRONT);
        // The name of the front, and then one more extension of its bytes.
        let mut twice = for_client(&[FRONT]);
        let second = CustomExtension::from_oid_content(&[2, 5, 29, 17], only_name.clone());
        twice.custom_extensions = vec![second];
        let (certificate, _) = signed(&ca("front"), twice);
        let certificate = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
        assert!(!has_only_name(&certificate, &only_name));
    }

    #[test]
    fn the_subject_alt_name_of_a_name_is_the_one_that_rcgen_writes() {
        let ca = ca("front");
        // A name on each side of each length where the header of the name
        // or of the list of names gets one more byte.
        for length in [125, 126, 127, 128, 252, 253] {
            let name = "a".repeat(length);
            let (certificate, _) = signed(&ca, for_client(&[&name]));
            let certificate = CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap();
            let (_, parsed) = X509Certificate::from_der(&certificate).unwrap();
            let names = parsed.get_extension_unique(&OID_X509_EXT_SUBJECT_ALT_NAME);
            let names = names.unwrap().unwrap().value;
            assert_eq!(names, subject_alt_name(&name), "{length}");
        }
    }

    #[test]
    fn the_name_refuses_a_certificate_after_the_chain_took_it() {
        let (front_ca, agents_ca) = (ca("front"), ca("agents"));
        let der = |pem: &str| CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(der(&front_ca.0)).unwrap();
        let provider = Arc::new(aws_lc_rs::default_provider());
        let chain = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider);
        let front_only = FrontOnly {
            chain: chain.build().unwrap(),
            only_name: subject_alt_name(FRONT),
        };
        let verify = |(certificate, _): &(String, String)| {
            let verified = front_only.verify_client_cert(&der(certificate), &[], UnixTime::now());
            verified.map(|_| ())
        };
        assert_eq!(verify(&front_of(&front_ca)), Ok(()));
        // A valid certificate with another name: rustls sends the alert
        // `access_denied`.
        let other = signed(&front_ca, for_client(&["other.test"]));
        let no_access = CertificateError::ApplicationVerificationFailure;
        assert_eq!(verify(&other), Err(no_access.into()));
        // A certificate that the chain does not take keeps the error of the
        // chain, with the name of the front or with no name.
        let unknown: rustls::Error = CertificateError::UnknownIssuer.into();
        for client in [front_of(&agents_ca), agent_of(&agents_ca)] {
            assert_eq!(verify(&client), Err(unknown.clone()));
        }
    }

    #[test]
    fn the_api_needs_a_ca_of_its_clients() {
        let (certificate, key) = endpoint::tests::certificate("driver.test");
        let tls = |roots: &str| {
            tls(
                certificate.as_bytes(),
                key.as_bytes(),
                "driver.test",
                roots.as_bytes(),
                FRONT,
            )
        };
        assert!(tls(&ca("front").0).is_ok());
        let err = tls("").unwrap_err();
        assert!(err.starts_with("the CA of the clients: "), "{err}");
    }
}
