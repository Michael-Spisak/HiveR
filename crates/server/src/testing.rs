//! Helpers for tests: a fixed EC key standing in for the SSO, and a ready `AppState`.
//! Compiled only with the `testing` feature.

use std::sync::Arc;

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, encode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::{
    app::AppState,
    auth::{Auth, SESSION_COOKIE, jwt::Verifier, limiter::RateLimiter},
    blobs::BlobStore,
    crypto::Crypto,
};

pub const ISSUER: &str = "https://sso.test";
pub const PUBLIC_URL: &str = "https://hiver.test";
pub const CLIENT_ID: &str = "hiver";
pub const CLIENT_SECRET: &str = "test-client-secret";
pub const KID: &str = "test-key";

const PRIVATE: &str = include_str!("../testdata/test-ec.pem");
const PUBLIC: &str = include_str!("../testdata/test-ec.pub.pem");
const OTHER_PRIVATE: &str = include_str!("../testdata/other-ec.pem");

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// Sign arbitrary claims with header `typ`. `forged` uses an unrelated key.
pub fn sign_claims(claims: &Value, typ: &str, forged: bool) -> String {
    let pem = if forged { OTHER_PRIVATE } else { PRIVATE };
    let mut h = Header::new(Algorithm::ES256);
    h.kid = Some(KID.into());
    h.typ = Some(typ.into());
    encode(
        &h,
        claims,
        &EncodingKey::from_ec_pem(pem.as_bytes()).expect("test key"),
    )
    .expect("sign")
}

/// Claims every SSO token carries, addressed to HiveR.
pub fn claims() -> Value {
    json!({ "iss": ISSUER, "aud": CLIENT_ID, "exp": now() + 300, "iat": now() })
}

/// Claims of a `client_credentials` token for `client_id`.
pub fn service_claims(client_id: &str, scope: &str) -> Value {
    let mut c = claims();
    c["sub"] = json!(client_id);
    c["client_id"] = json!(client_id);
    c["scope"] = json!(scope);
    c
}

pub fn service_token(client_id: &str, scope: &str) -> String {
    sign_claims(&service_claims(client_id, scope), "at+jwt", false)
}

/// What an app sends.
pub fn app_token(client_id: &str) -> String {
    service_token(client_id, "hiver:jobs hiver:ai")
}

/// What `hiverctl` sends. The email doubles as the client id, so audit rows name it.
pub fn admin_token(email: &str) -> String {
    service_token(email, "hiver:admin")
}

/// A browser login session: the `Cookie` header value and the CSRF token.
pub async fn session(pool: &PgPool, email: &str) -> (String, String) {
    let token = uuid::Uuid::new_v4().to_string();
    let csrf = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO admin_sessions (token_hash, sub, sid, email, csrf, expires_at) \
         VALUES ($1, $2, $3, $2, $4, now() + interval '1 hour')",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(email)
    .bind(format!("sid-{email}"))
    .bind(&csrf)
    .execute(pool)
    .await
    .expect("session");
    (format!("{SESSION_COOKIE}={token}"), csrf)
}

pub fn auth() -> Arc<Auth> {
    auth_for(ISSUER)
}

/// As [`auth`], with the SSO's token endpoint somewhere else (a local fake).
pub fn auth_for(issuer: &str) -> Arc<Auth> {
    let key = DecodingKey::from_ec_pem(PUBLIC.as_bytes()).expect("test public key");
    Arc::new(Auth {
        verifier: Verifier::with_keys(issuer, vec![(KID.into(), key)]),
        issuer: issuer.into(),
        client_id: CLIENT_ID.into(),
        client_secret: CLIENT_SECRET.into(),
        public_url: PUBLIC_URL.into(),
    })
}

pub async fn state(pool: PgPool) -> AppState {
    let dir = std::env::temp_dir().join(format!("hiver-test-blobs-{}", uuid::Uuid::new_v4()));
    crate::registry::sync(&pool).await.expect("registry sync");
    AppState {
        pool,
        auth: auth(),
        limiter: Arc::new(RateLimiter::default()),
        blobs: Arc::new(
            BlobStore::new(dir, 1024 * 1024, &[7; 32])
                .await
                .expect("blob dir"),
        ),
        crypto: Arc::new(Crypto::new(&[9; 32])),
        lease_secs: 60,
        hub: Default::default(),
        ui_login: true,
        node_bundle: None,
        web_dir: None,
    }
}
