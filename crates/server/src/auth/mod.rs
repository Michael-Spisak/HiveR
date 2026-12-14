//! Authentication and role separation (OWASP API2 and API5).
//!
//! Three extractors, three roles. A handler takes exactly one of them, so a route cannot be
//! reached by the wrong role. Each role needs TWO credentials that name the same principal:
//! - the Cloudflare Access JWT for that role's Access application (checked here, against its AUD), and
//! - a hashed, revocable secret (`hvr_app_…` or `hvr_node_…`), or for admins an allow-listed email.
//!
//! Every failure is the same `401`. The reason goes to the log only.

pub mod jwt;
pub mod limiter;

use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, request::Parts},
};
use hiver_core::keys::{self, KeyKind};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::{app::AppState, error::ApiError};

pub const ACCESS_HEADER: &str = "cf-access-jwt-assertion";

pub struct Auth {
    pub verifier: jwt::AccessVerifier,
    pub aud_api: String,
    pub aud_agent: String,
    pub aud_admin: String,
}

fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

fn deny(reason: &str) -> ApiError {
    tracing::warn!(reason, "authentication failed");
    ApiError::unauthorized()
}

async fn access_claims(parts: &Parts, st: &AppState, aud: &str) -> Result<jwt::Claims, ApiError> {
    let token = parts
        .headers
        .get(ACCESS_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| deny("no access jwt"))?;
    st.auth
        .verifier
        .verify(token, aud)
        .await
        .map_err(|e| deny(&e.to_string()))
}

/// Compare against a stored hash without leaking where they differ.
fn same_hash(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

// ------------------------------------------------------------------ app

#[derive(Debug, Clone)]
pub struct AppIdentity {
    pub app_id: Uuid,
    pub name: String,
    pub allowed_job_types: Vec<String>,
    pub ai_enabled: bool,
}

pub struct AppAuth(pub AppIdentity);

#[derive(sqlx::FromRow)]
struct AppRow(Uuid, String, Vec<String>, i32, Vec<u8>, bool);

impl FromRequestParts<AppState> for AppAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        let claims = access_claims(parts, st, &st.auth.aud_api).await?;
        let client_id = claims
            .common_name
            .filter(|_| claims.email.is_none())
            .ok_or_else(|| deny("not a service token"))?;
        let key = bearer(&parts.headers)
            .and_then(|b| keys::parse(KeyKind::App, b))
            .ok_or_else(|| deny("bad api key format"))?;

        let row: Option<AppRow> = sqlx::query_as(
            "SELECT a.id, a.name, a.allowed_job_types, a.rate_per_sec, k.key_hash, a.ai_enabled \
             FROM app_keys k JOIN apps a ON a.id = k.app_id \
             WHERE k.prefix = $1 AND k.revoked_at IS NULL AND (k.expires_at IS NULL OR k.expires_at > now()) \
               AND a.enabled AND a.access_client_id = $2",
        )
        .bind(&key.prefix)
        .bind(&client_id)
        .fetch_optional(&st.pool)
        .await
        .map_err(|e| ApiError::from(crate::queue::QueueError::from(e)))?;

        // Unknown prefix still does one comparison, so timing does not say which prefixes exist.
        let AppRow(id, name, allowed, rate, hash, ai_enabled) = row
            .unwrap_or_else(|| AppRow(Uuid::nil(), String::new(), vec![], 1, vec![0; 32], false));
        if !same_hash(&hash, &key.hash) || id.is_nil() {
            return Err(deny("api key or client id mismatch"));
        }
        if !st.limiter.allow(id, rate) {
            return Err(ApiError::new(
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "too many requests",
            ));
        }
        Ok(AppAuth(AppIdentity {
            app_id: id,
            name,
            allowed_job_types: allowed,
            ai_enabled,
        }))
    }
}

// ------------------------------------------------------------------ node (worker)

#[derive(Debug, Clone)]
pub struct NodeIdentity {
    pub node_id: Uuid,
}

pub struct NodeAuth(pub NodeIdentity);

impl FromRequestParts<AppState> for NodeAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        let claims = access_claims(parts, st, &st.auth.aud_agent).await?;
        let client_id = claims
            .common_name
            .filter(|_| claims.email.is_none())
            .ok_or_else(|| deny("not a service token"))?;
        let key = bearer(&parts.headers)
            .and_then(|b| keys::parse(KeyKind::Node, b))
            .ok_or_else(|| deny("bad node token format"))?;

        let row: Option<(Uuid, Vec<u8>)> = sqlx::query_as(
            "SELECT id, token_hash FROM nodes \
             WHERE token_prefix = $1 AND revoked_at IS NULL AND enabled AND access_client_id = $2",
        )
        .bind(&key.prefix)
        .bind(&client_id)
        .fetch_optional(&st.pool)
        .await
        .map_err(|e| ApiError::from(crate::queue::QueueError::from(e)))?;

        let (id, hash) = row.unwrap_or_else(|| (Uuid::nil(), vec![0; 32]));
        if !same_hash(&hash, &key.hash) || id.is_nil() {
            return Err(deny("node token or client id mismatch"));
        }
        Ok(NodeAuth(NodeIdentity { node_id: id }))
    }
}

// ------------------------------------------------------------------ admin

#[derive(Debug, Clone)]
pub struct AdminIdentity {
    pub email: String,
}

pub struct AdminAuth(pub AdminIdentity);

impl FromRequestParts<AppState> for AdminAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        let claims = access_claims(parts, st, &st.auth.aud_admin).await?;
        let email = claims
            .email
            .map(|e| e.to_lowercase())
            .ok_or_else(|| deny("no email in admin jwt"))?;
        let known: Option<(String,)> =
            sqlx::query_as("SELECT email FROM admin_users WHERE email = $1")
                .bind(&email)
                .fetch_optional(&st.pool)
                .await
                .map_err(|e| ApiError::from(crate::queue::QueueError::from(e)))?;
        if known.is_none() {
            return Err(deny("email is not an admin"));
        }
        Ok(AdminAuth(AdminIdentity { email }))
    }
}
