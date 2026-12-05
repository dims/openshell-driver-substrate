// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Verifies a Substrate actor JWT against a key of the IdP.

use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;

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
pub struct Token<'a> {
    token: &'a str,
    algorithm: Algorithm,
    key_id: String,
}

impl<'a> Token<'a> {
    pub fn parse(token: &'a str) -> Result<Self, String> {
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
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// The actor the token names, as `atespace/name`, and its uid.
    pub fn verify(
        &self,
        key: &Jwk,
        issuer: &str,
        audience: &str,
    ) -> Result<(String, String), String> {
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
