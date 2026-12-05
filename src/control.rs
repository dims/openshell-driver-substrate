// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The `ateapi.Control` calls the driver makes, and the client that makes
//! them against ate-api-server.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tonic::metadata::MetadataValue;
use tonic::service::{Interceptor, interceptor::InterceptedService};
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Status};

use crate::{SubstrateDriverError, ateapi};

/// The `ateapi.Control` RPCs the driver uses. A call returns the part of the
/// response the driver reads.
#[tonic::async_trait]
pub trait Control: Send + Sync {
    async fn get_atespace(&self, req: ateapi::GetAtespaceRequest) -> Result<(), Status>;
    async fn create_atespace(&self, req: ateapi::CreateAtespaceRequest) -> Result<(), Status>;
    async fn create_actor_template(
        &self,
        req: ateapi::CreateActorTemplateRequest,
    ) -> Result<(), Status>;
    async fn get_actor_template(
        &self,
        req: ateapi::GetActorTemplateRequest,
    ) -> Result<ateapi::ActorTemplate, Status>;
    async fn delete_actor_template(
        &self,
        req: ateapi::DeleteActorTemplateRequest,
    ) -> Result<(), Status>;
    async fn create_actor(&self, req: ateapi::CreateActorRequest) -> Result<(), Status>;
    async fn create_actor_egress_policy(
        &self,
        req: ateapi::CreateActorEgressPolicyRequest,
    ) -> Result<(), Status>;
    async fn get_actor(&self, req: ateapi::GetActorRequest) -> Result<ateapi::Actor, Status>;
    async fn list_actors(
        &self,
        req: ateapi::ListActorsRequest,
    ) -> Result<ateapi::ListActorsResponse, Status>;
    async fn resume_actor(&self, req: ateapi::ResumeActorRequest) -> Result<(), Status>;
    async fn suspend_actor(&self, req: ateapi::SuspendActorRequest) -> Result<(), Status>;
    async fn revert_actor(&self, req: ateapi::RevertActorRequest) -> Result<(), Status>;
    async fn delete_actor(&self, req: ateapi::DeleteActorRequest) -> Result<(), Status>;
}

/// How to reach `ate-api-server`.
#[derive(Debug, Clone, Default)]
pub struct ApiConfig {
    /// gRPC endpoint, `host:port` (e.g. `127.0.0.1:8080` when
    /// port-forwarded).
    pub endpoint: String,
    /// Path to the CA bundle used to verify `ate-api-server`'s
    /// certificate. Set to dial `https://`; unset dials plaintext
    /// (development only).
    pub tls_ca_path: Option<PathBuf>,
    /// Optional mTLS client certificate. Pair with `client_key_path`.
    pub client_cert_path: Option<PathBuf>,
    /// Optional mTLS client private key.
    pub client_key_path: Option<PathBuf>,
    /// Optional TLS server-name override for the `ate-api-server`
    /// certificate. Derived from `endpoint`'s host when unset.
    pub tls_server_name: Option<String>,
    /// Path to a bearer token file (e.g. a projected Kubernetes
    /// ServiceAccount token), read for every call, so rotated tokens are
    /// picked up without a driver restart. Unset disables bearer auth.
    pub bearer_token_path: Option<PathBuf>,
}

/// Tonic interceptor that injects `Authorization: Bearer <jwt>` on every
/// outbound RPC. A `None` token makes the interceptor a no-op, so the same
/// type covers both the authenticated and the plaintext-dev path.
#[derive(Clone)]
struct AuthInterceptor {
    bearer: Option<Arc<String>>,
}

impl std::fmt::Debug for AuthInterceptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthInterceptor")
            .field("bearer", &self.bearer.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Interceptor for AuthInterceptor {
    fn call(&mut self, mut req: Request<()>) -> Result<Request<()>, Status> {
        if let Some(token) = self.bearer.as_deref() {
            let header: MetadataValue<_> = format!("Bearer {token}")
                .parse()
                .map_err(|_| Status::internal("bearer token is not a valid HTTP header"))?;
            req.metadata_mut().insert("authorization", header);
        }
        Ok(req)
    }
}

type ControlClient =
    ateapi::control_client::ControlClient<InterceptedService<Channel, AuthInterceptor>>;

/// `Control` on a channel to `ate-api-server`. The channel connects at the
/// first call, and again after it loses the connection.
pub struct ApiControl {
    channel: Channel,
    bearer_token_path: Option<PathBuf>,
}

impl ApiControl {
    /// Reads the TLS files and dials nothing. Needs a tokio runtime.
    pub fn new(config: ApiConfig) -> Result<Self, SubstrateDriverError> {
        let tls = load_tls_config(&config)?;
        let invalid = |source| SubstrateDriverError::InvalidEndpoint {
            endpoint: config.endpoint.clone(),
            source,
        };
        let scheme = if tls.is_some() { "https" } else { "http" };
        let mut endpoint =
            Endpoint::from_shared(format!("{scheme}://{}", config.endpoint)).map_err(invalid)?;
        if let Some(tls) = tls {
            endpoint = endpoint.tls_config(tls).map_err(invalid)?;
        }
        Ok(Self {
            channel: endpoint.connect_lazy(),
            bearer_token_path: config.bearer_token_path,
        })
    }

    /// A client for one call, with the bearer token as the file has it now.
    async fn client(&self) -> Result<ControlClient, SubstrateDriverError> {
        let auth = load_auth_interceptor(self.bearer_token_path.as_deref()).await?;
        Ok(ateapi::control_client::ControlClient::with_interceptor(
            self.channel.clone(),
            auth,
        ))
    }
}

async fn load_auth_interceptor(
    path: Option<&Path>,
) -> Result<AuthInterceptor, SubstrateDriverError> {
    let Some(path) = path else {
        return Ok(AuthInterceptor { bearer: None });
    };
    let raw = tokio::fs::read_to_string(path).await.map_err(|source| {
        SubstrateDriverError::CredentialFile {
            path: path.display().to_string(),
            source,
        }
    })?;
    // Kubernetes projected SA tokens carry a trailing newline that
    // bearer-token validators reject; strip it once here.
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SubstrateDriverError::CredentialFile {
            path: path.display().to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "bearer token file is empty",
            ),
        });
    }
    Ok(AuthInterceptor {
        bearer: Some(Arc::new(trimmed.to_string())),
    })
}

fn load_tls_config(
    cfg: &ApiConfig,
) -> Result<Option<tonic::transport::ClientTlsConfig>, SubstrateDriverError> {
    let read = |path: &PathBuf| {
        std::fs::read(path).map_err(|source| SubstrateDriverError::CredentialFile {
            path: path.display().to_string(),
            source,
        })
    };
    let Some(ca_path) = cfg.tls_ca_path.as_ref() else {
        if cfg.client_cert_path.is_some()
            || cfg.client_key_path.is_some()
            || cfg.tls_server_name.is_some()
        {
            return Err(SubstrateDriverError::CredentialFile {
                path: String::from("api_tls_ca_path"),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "a client certificate or a TLS server name needs api_tls_ca_path; without it the driver dials plaintext",
                ),
            });
        }
        return Ok(None);
    };
    let mut tls = tonic::transport::ClientTlsConfig::new()
        .ca_certificate(tonic::transport::Certificate::from_pem(read(ca_path)?));

    match (cfg.client_cert_path.as_ref(), cfg.client_key_path.as_ref()) {
        (Some(cert), Some(key)) => {
            tls = tls.identity(tonic::transport::Identity::from_pem(
                read(cert)?,
                read(key)?,
            ));
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(SubstrateDriverError::CredentialFile {
                path: String::from("api_client_cert_path + api_client_key_path"),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "both mTLS client cert and key must be set together",
                ),
            });
        }
        (None, None) => {}
    }
    if let Some(name) = cfg.tls_server_name.as_deref() {
        tls = tls.domain_name(name);
    }
    Ok(Some(tls))
}

#[tonic::async_trait]
impl Control for ApiControl {
    async fn get_atespace(&self, req: ateapi::GetAtespaceRequest) -> Result<(), Status> {
        self.client().await?.get_atespace(req).await?;
        Ok(())
    }

    async fn create_atespace(&self, req: ateapi::CreateAtespaceRequest) -> Result<(), Status> {
        self.client().await?.create_atespace(req).await?;
        Ok(())
    }

    async fn create_actor_template(
        &self,
        req: ateapi::CreateActorTemplateRequest,
    ) -> Result<(), Status> {
        self.client().await?.create_actor_template(req).await?;
        Ok(())
    }

    async fn get_actor_template(
        &self,
        req: ateapi::GetActorTemplateRequest,
    ) -> Result<ateapi::ActorTemplate, Status> {
        let resp = self.client().await?.get_actor_template(req).await?;
        Ok(resp.into_inner())
    }

    async fn delete_actor_template(
        &self,
        req: ateapi::DeleteActorTemplateRequest,
    ) -> Result<(), Status> {
        self.client().await?.delete_actor_template(req).await?;
        Ok(())
    }

    async fn create_actor(&self, req: ateapi::CreateActorRequest) -> Result<(), Status> {
        self.client().await?.create_actor(req).await?;
        Ok(())
    }

    async fn create_actor_egress_policy(
        &self,
        req: ateapi::CreateActorEgressPolicyRequest,
    ) -> Result<(), Status> {
        self.client().await?.create_actor_egress_policy(req).await?;
        Ok(())
    }

    async fn get_actor(&self, req: ateapi::GetActorRequest) -> Result<ateapi::Actor, Status> {
        Ok(self.client().await?.get_actor(req).await?.into_inner())
    }

    async fn list_actors(
        &self,
        req: ateapi::ListActorsRequest,
    ) -> Result<ateapi::ListActorsResponse, Status> {
        Ok(self.client().await?.list_actors(req).await?.into_inner())
    }

    async fn resume_actor(&self, req: ateapi::ResumeActorRequest) -> Result<(), Status> {
        self.client().await?.resume_actor(req).await?;
        Ok(())
    }

    async fn suspend_actor(&self, req: ateapi::SuspendActorRequest) -> Result<(), Status> {
        self.client().await?.suspend_actor(req).await?;
        Ok(())
    }

    async fn revert_actor(&self, req: ateapi::RevertActorRequest) -> Result<(), Status> {
        self.client().await?.revert_actor(req).await?;
        Ok(())
    }

    async fn delete_actor(&self, req: ateapi::DeleteActorRequest) -> Result<(), Status> {
        self.client().await?.delete_actor(req).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_dials_nothing_and_a_call_reports_the_refused_connection() {
        // Port 1 on loopback refuses the connection.
        let api = ApiControl::new(ApiConfig {
            endpoint: "127.0.0.1:1".to_string(),
            ..Default::default()
        })
        .unwrap();
        let status = api
            .get_actor(ateapi::GetActorRequest::default())
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unavailable, "{status}");
    }

    #[tokio::test]
    async fn new_rejects_an_endpoint_that_is_no_authority() {
        let err = ApiControl::new(ApiConfig {
            endpoint: "not an endpoint".to_string(),
            ..Default::default()
        })
        .err()
        .unwrap();
        assert!(matches!(err, SubstrateDriverError::InvalidEndpoint { .. }));
    }

    #[test]
    fn load_tls_config_none_when_unconfigured() {
        assert!(load_tls_config(&ApiConfig::default()).unwrap().is_none());
    }

    #[tokio::test]
    async fn auth_interceptor_none_when_no_token_path() {
        let interceptor = load_auth_interceptor(None).await.unwrap();
        assert!(interceptor.bearer.is_none());
    }

    #[tokio::test]
    async fn auth_interceptor_reads_and_trims_token_from_file() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        let mut f = std::fs::File::create(&token_path).unwrap();
        writeln!(f, "eyJhbGciOiJSUzI1NiJ9.payload.sig").unwrap();
        let interceptor = load_auth_interceptor(Some(&token_path)).await.unwrap();
        let token = interceptor.bearer.as_deref().unwrap();
        assert_eq!(token, "eyJhbGciOiJSUzI1NiJ9.payload.sig");
    }

    #[tokio::test]
    async fn auth_interceptor_rejects_empty_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        std::fs::write(&token_path, "   \n  \n").unwrap();
        let err = load_auth_interceptor(Some(&token_path)).await.unwrap_err();
        assert!(matches!(err, SubstrateDriverError::CredentialFile { .. }));
    }

    #[test]
    fn auth_interceptor_injects_bearer_header() {
        let mut interceptor = AuthInterceptor {
            bearer: Some(Arc::new("xyz".to_string())),
        };
        let req = interceptor.call(Request::new(())).unwrap();
        let value = req
            .metadata()
            .get("authorization")
            .expect("authorization header present");
        assert_eq!(value.to_str().unwrap(), "Bearer xyz");
    }

    #[test]
    fn auth_interceptor_noop_when_token_absent() {
        let mut interceptor = AuthInterceptor { bearer: None };
        let req = interceptor.call(Request::new(())).unwrap();
        assert!(req.metadata().get("authorization").is_none());
    }

    #[test]
    fn load_tls_config_rejects_tls_settings_without_a_ca() {
        let err = load_tls_config(&ApiConfig {
            tls_server_name: Some("api.ate-system.svc".to_string()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(matches!(err, SubstrateDriverError::CredentialFile { .. }));
    }

    #[test]
    fn load_tls_config_rejects_half_mtls_pair() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, "").unwrap();
        let err = load_tls_config(&ApiConfig {
            tls_ca_path: Some(ca),
            client_cert_path: Some("/nonexistent/cert.pem".into()),
            client_key_path: None,
            ..Default::default()
        })
        .unwrap_err();
        assert!(matches!(err, SubstrateDriverError::CredentialFile { .. }));
    }
}
