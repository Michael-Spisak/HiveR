//! Authentication and role separation (OWASP API2 and API5).
//!
//! A handler takes exactly one extractor, so a route cannot be reached by the wrong role:
//! - apps ([`AppAuth`], [`AiAuth`]): an SSO service token for this audience with the matching scope,
//! - nodes ([`NodeAuth`]): a hashed, revocable `hvr_node_…` token,
//! - admins ([`AdminAuth`]): an SSO login session (cookie plus CSRF check), or a service token with
//!   `hiver:admin` for `hiverctl`.
//!
//! Failures are a plain `401`. The reason goes to the log only.

pub mod jwt;
pub mod limiter;

use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, Method, StatusCode, request::Parts},
};
use hiver_core::keys;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::{app::AppState, error::ApiError, queue::QueueError};

pub const SESSION_COOKIE: &str = "__Host-hiver_session";
pub const SCOPE_JOBS: &str = "hiver:jobs";
pub const SCOPE_AI: &str = "hiver:ai";
pub const SCOPE_ADMIN: &str = "hiver:admin";
/// Failed attempts per source address: this many per second, twice that in a burst.
const FAILURES_PER_SEC: i32 = 10;

pub struct Auth {
    pub verifier: jwt::Verifier,
    /// Base URL of the SSO, without a trailing slash.
    pub issuer: String,
    /// Our SSO client id. It is also the audience service tokens must name.
    pub client_id: String,
    pub client_secret: String,
    /// Where browsers reach HiveR, without a trailing slash.
    pub public_url: String,
}

fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

pub fn cookie<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get_all("cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('='))
}

/// The address cloudflared reports. The server only listens on loopback, so clients cannot set it
/// without going through the tunnel, which overwrites it.
fn source(h: &HeaderMap) -> Uuid {
    let ip = h
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("local");
    let d = Sha256::digest(ip.as_bytes());
    Uuid::from_bytes(d[..16].try_into().unwrap_or_default())
}

/// Refuse an address that keeps failing before doing any work for it.
fn gate(parts: &Parts, st: &AppState) -> Result<(), ApiError> {
    if st
        .limiter
        .exhausted(source(&parts.headers), FAILURES_PER_SEC)
    {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many requests",
        ));
    }
    Ok(())
}

fn deny(parts: &Parts, st: &AppState, reason: &str) -> ApiError {
    st.limiter.allow(source(&parts.headers), FAILURES_PER_SEC);
    tracing::warn!(reason, "authentication failed");
    ApiError::unauthorized()
}

fn db(e: sqlx::Error) -> ApiError {
    ApiError::from(QueueError::from(e))
}

/// Compare without leaking where the values differ.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// A verified `client_credentials` token: who calls, and what it may do.
struct Service {
    client_id: String,
    scope: String,
}

impl Service {
    fn has(&self, wanted: &str) -> bool {
        self.scope.split_whitespace().any(|s| s == wanted)
    }
}

async fn service(parts: &Parts, st: &AppState) -> Result<Service, ApiError> {
    let token = bearer(&parts.headers).ok_or_else(|| deny(parts, st, "no bearer token"))?;
    let c = st
        .auth
        .verifier
        .verify(token, &st.auth.client_id, "at+jwt")
        .await
        .map_err(|e| deny(parts, st, &e.to_string()))?;
    let text = |k: &str| c[k].as_str().unwrap_or_default().to_owned();
    let (sub, client_id) = (text("sub"), text("client_id"));
    // A person's access token has a user id as `sub`; only a service token names itself.
    if client_id.is_empty() || sub != client_id {
        return Err(deny(parts, st, "not a service token"));
    }
    Ok(Service {
        client_id,
        scope: text("scope"),
    })
}

fn forbidden(code: &'static str) -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        code,
        "the token lacks the needed scope",
    )
}

// ------------------------------------------------------------------ app

#[derive(Debug, Clone)]
pub struct AppIdentity {
    pub app_id: Uuid,
    pub name: String,
    pub allowed_job_types: Vec<String>,
    pub ai_enabled: bool,
}

/// Jobs and blobs: scope `hiver:jobs`.
pub struct AppAuth(pub AppIdentity);

/// Chat and embeddings: scope `hiver:ai`.
pub struct AiAuth(pub AppIdentity);

#[derive(sqlx::FromRow)]
struct AppRow(Uuid, String, Vec<String>, i32, bool);

async fn app(parts: &Parts, st: &AppState, scope: &str) -> Result<AppIdentity, ApiError> {
    gate(parts, st)?;
    let s = service(parts, st).await?;
    if !s.has(scope) {
        return Err(forbidden("missing_scope"));
    }
    let row: Option<AppRow> = sqlx::query_as(
        "SELECT id, name, allowed_job_types, rate_per_sec, ai_enabled FROM apps \
         WHERE sso_client_id = $1 AND enabled",
    )
    .bind(&s.client_id)
    .fetch_optional(&st.pool)
    .await
    .map_err(db)?;
    let AppRow(app_id, name, allowed_job_types, rate, ai_enabled) =
        row.ok_or_else(|| deny(parts, st, "client is not a registered app"))?;
    if !st.limiter.allow(app_id, rate) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many requests",
        ));
    }
    Ok(AppIdentity {
        app_id,
        name,
        allowed_job_types,
        ai_enabled,
    })
}

impl FromRequestParts<AppState> for AppAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        app(parts, st, SCOPE_JOBS).await.map(AppAuth)
    }
}

impl FromRequestParts<AppState> for AiAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        app(parts, st, SCOPE_AI).await.map(AiAuth)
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
        gate(parts, st)?;
        let key = bearer(&parts.headers)
            .and_then(keys::parse)
            .ok_or_else(|| deny(parts, st, "bad node token format"))?;

        let row: Option<(Uuid, Vec<u8>)> = sqlx::query_as(
            "SELECT id, token_hash FROM nodes \
             WHERE token_prefix = $1 AND revoked_at IS NULL AND enabled",
        )
        .bind(&key.prefix)
        .fetch_optional(&st.pool)
        .await
        .map_err(db)?;

        // Unknown prefix still does one comparison, so timing does not say which prefixes exist.
        let (id, hash) = row.unwrap_or_else(|| (Uuid::nil(), vec![0; 32]));
        if !same(&hash, &key.hash) || id.is_nil() {
            return Err(deny(parts, st, "node token mismatch"));
        }
        Ok(NodeAuth(NodeIdentity { node_id: id }))
    }
}

// ------------------------------------------------------------------ admin

#[derive(Debug, Clone)]
pub struct AdminIdentity {
    pub email: String,
    /// What a browser must send as `x-csrf-token`. Empty for service tokens.
    pub csrf: String,
}

/// A login session found through the cookie.
pub struct Session {
    pub email: String,
    pub csrf: String,
}

pub async fn session(parts: &Parts, st: &AppState) -> Result<Session, ApiError> {
    gate(parts, st)?;
    // A missing or expired cookie is the normal first visit, not an attack: not counted.
    let token = cookie(&parts.headers, SESSION_COOKIE).ok_or_else(ApiError::unauthorized)?;
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT email, csrf FROM admin_sessions WHERE token_hash = $1 AND expires_at > now()",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .fetch_optional(&st.pool)
    .await
    .map_err(db)?;
    let (email, csrf) = row.ok_or_else(ApiError::unauthorized)?;
    Ok(Session { email, csrf })
}

/// State changes from a browser need our own `Origin` and the session's CSRF token.
pub fn check_csrf(h: &HeaderMap, origin_ok: bool, expected: &str) -> Result<(), ApiError> {
    let token_ok = h
        .get("x-csrf-token")
        .is_some_and(|t| same(t.as_bytes(), expected.as_bytes()));
    if !(origin_ok && token_ok) {
        tracing::warn!(origin_ok, token_ok, "csrf check failed");
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "csrf",
            "request rejected",
        ));
    }
    Ok(())
}

pub struct AdminAuth(pub AdminIdentity);

fn is_local(host: &str) -> bool {
    let name = host.rsplit_once(':').map_or(host, |(n, _)| n);
    matches!(name, "127.0.0.1" | "localhost")
}

impl FromRequestParts<AppState> for AdminAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        if bearer(&parts.headers).is_some() {
            gate(parts, st)?;
            let s = service(parts, st).await?;
            if !s.has(SCOPE_ADMIN) {
                return Err(forbidden("missing_scope"));
            }
            return Ok(AdminAuth(AdminIdentity {
                email: s.client_id,
                csrf: String::new(),
            }));
        }
        let get = |n: &str| parts.headers.get(n).and_then(|v| v.to_str().ok());
        let (email, csrf, origin_ok) = if st.ui_login {
            let s = session(parts, st).await?;
            let origin_ok = get("origin") == Some(st.auth.public_url.as_str());
            (s.email, s.csrf, origin_ok)
        } else {
            let host = get("host").filter(|h| is_local(h));
            // Behind a tunnel, or reached under a name (DNS rebinding): not local.
            let proxied = get("cf-ray").is_some() || get("cf-connecting-ip").is_some();
            let host = host
                .filter(|_| !proxied)
                .ok_or_else(ApiError::unauthorized)?;
            let origin_ok = get("origin") == Some(format!("http://{host}").as_str());
            ("local".into(), st.crypto.csrf_token("local"), origin_ok)
        };
        if !matches!(parts.method, Method::GET | Method::HEAD) {
            check_csrf(&parts.headers, origin_ok, &csrf)?;
        }
        Ok(AdminAuth(AdminIdentity { email, csrf }))
    }
}
