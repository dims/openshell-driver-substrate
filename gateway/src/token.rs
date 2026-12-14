// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The gateway's supervisor token, in the Secret that the supervisor pods
//! mount, as OpenShell's Kubernetes driver writes it.

use std::collections::BTreeMap;
use std::time::Duration;

use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, ObjectMeta, Patch, PatchParams};
use openshell_supervisor_control::SupervisorCredential;

/// The supervisor reads this key as its token file.
const KEY: &str = "token";
/// The expiry of the token in Unix seconds, for an operator.
const EXPIRES_AT: &str = "openshell.ai/supervisor-token-expires-at";
pub const RETRY: Duration = Duration::from_secs(5);
/// The client has no limit for the time of a reply.
const PATCH: Duration = Duration::from_secs(30);

/// The Secrets of the namespace, with the Kubernetes credential of the pod.
pub fn secrets(namespace: &str) -> Result<Api<Secret>, String> {
    let config = kube::Config::incluster()
        .map_err(|e| format!("the pod has no Kubernetes credential: {e}"))?;
    let client =
        kube::Client::try_from(config).map_err(|e| format!("no Kubernetes client: {e}"))?;
    Ok(Api::namespaced(client, namespace))
}

/// Puts the token into the Secret `name`, which is there already.
pub async fn write(
    secrets: &Api<Secret>,
    name: &str,
    credential: &SupervisorCredential,
) -> Result<(), String> {
    let secret = Secret {
        metadata: ObjectMeta {
            annotations: Some(BTreeMap::from([(
                EXPIRES_AT.to_string(),
                credential.expires_at.to_string(),
            )])),
            ..ObjectMeta::default()
        },
        string_data: Some(BTreeMap::from([(
            KEY.to_string(),
            credential.token.expose_secret().to_string(),
        )])),
        ..Secret::default()
    };
    let (params, patch) = (PatchParams::default(), Patch::Merge(&secret));
    let full_name = format!("{}/{name}", secrets.namespace().unwrap_or_default());
    tokio::time::timeout(PATCH, secrets.patch(name, &params, &patch))
        .await
        .map_err(|_| {
            format!(
                "the Secret {full_name} took no supervisor token in {} s",
                PATCH.as_secs()
            )
        })?
        .map_err(|error| match &error {
            kube::Error::Api(status) if status.code == 404 => format!(
                "the Secret {full_name} of the supervisor token does not exist: create it empty"
            ),
            kube::Error::Api(status) if status.code == 403 => format!(
                "the gateway may not patch the Secret {full_name} of the supervisor token: its Role needs the verb patch on that Secret"
            ),
            _ => format!("the Secret {full_name} did not take the supervisor token: {error}"),
        })?;
    Ok(())
}
