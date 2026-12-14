//! Verification of SSO tokens (ES256). Keys come from the SSO's JWKS endpoint.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde_json::Value;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum JwtError {
    #[error("malformed token")]
    Malformed,
    #[error("unknown signing key")]
    UnknownKey,
    #[error("invalid token: {0}")]
    Invalid(String),
}

type Keys = Vec<(String, DecodingKey)>;

enum Source {
    Static(Keys),
    Remote {
        url: String,
        http: reqwest::Client,
        cache: Mutex<Option<(Instant, Keys)>>,
    },
}

pub struct Verifier {
    issuer: String,
    source: Source,
}

const CACHE_TTL: Duration = Duration::from_secs(3600);
const REFETCH_MIN_GAP: Duration = Duration::from_secs(30);

impl Verifier {
    /// Production: fetch keys from `<issuer>/oidc/jwks.json`.
    pub fn remote(issuer: &str) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            issuer: issuer.to_owned(),
            source: Source::Remote {
                url: format!("{issuer}/oidc/jwks.json"),
                http,
                cache: Mutex::new(None),
            },
        })
    }

    /// Fixed keys. Used by tests, and by anything that already holds the public keys.
    pub fn with_keys(issuer: &str, keys: Keys) -> Self {
        Self {
            issuer: issuer.to_owned(),
            source: Source::Static(keys),
        }
    }

    async fn fetch(url: &str, http: &reqwest::Client) -> Result<Keys, JwtError> {
        let set: JwkSet = http
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| JwtError::Invalid(format!("jwks fetch: {e}")))?
            .json()
            .await
            .map_err(|e| JwtError::Invalid(format!("jwks parse: {e}")))?;
        Ok(set
            .keys
            .iter()
            .filter_map(|j| Some((j.common.key_id.clone()?, DecodingKey::from_jwk(j).ok()?)))
            .collect())
    }

    async fn key_for(&self, kid: &str) -> Result<DecodingKey, JwtError> {
        match &self.source {
            Source::Static(keys) => keys
                .iter()
                .find(|k| k.0 == kid)
                .map(|k| k.1.clone())
                .ok_or(JwtError::UnknownKey),
            Source::Remote { url, http, cache } => {
                let lookup = |c: &Option<(Instant, Keys)>| {
                    c.as_ref()
                        .filter(|(at, _)| at.elapsed() < CACHE_TTL)
                        .and_then(|(_, ks)| ks.iter().find(|k| k.0 == kid).map(|k| k.1.clone()))
                };
                if let Some(k) = lookup(&cache.lock().unwrap_or_else(|e| e.into_inner())) {
                    return Ok(k);
                }
                // Unknown kid or stale cache. Refetch, but not more than once per gap, so a
                // flood of forged `kid` values cannot turn into a flood of JWKS requests.
                let may_fetch = cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_none_or(|(at, _)| at.elapsed() >= REFETCH_MIN_GAP);
                if !may_fetch {
                    return Err(JwtError::UnknownKey);
                }
                let fresh = Self::fetch(url, http).await?;
                let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some((Instant::now(), fresh));
                lookup(&guard).ok_or(JwtError::UnknownKey)
            }
        }
    }

    /// Check signature, expiry, issuer, audience and the header `typ`. The SSO signs ID, access,
    /// logout and deletion tokens with one key, so callers must say which kind they expect.
    pub async fn verify(&self, token: &str, audience: &str, typ: &str) -> Result<Value, JwtError> {
        let header = decode_header(token).map_err(|_| JwtError::Malformed)?;
        if header.alg != Algorithm::ES256 {
            return Err(JwtError::Invalid("algorithm".into()));
        }
        if !header.typ.is_some_and(|t| t.eq_ignore_ascii_case(typ)) {
            return Err(JwtError::Invalid("token type".into()));
        }
        let kid = header.kid.ok_or(JwtError::Malformed)?;
        let key = self.key_for(&kid).await?;

        let mut v = Validation::new(Algorithm::ES256);
        v.set_audience(&[audience]);
        v.set_issuer(&[self.issuer.as_str()]);
        v.set_required_spec_claims(&["exp", "aud", "iss"]);
        v.leeway = 30;
        decode::<Value>(token, &key, &v)
            .map(|d| d.claims)
            .map_err(|e| JwtError::Invalid(e.to_string()))
    }
}
