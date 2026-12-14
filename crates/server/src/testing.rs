//! Helpers for tests: a fixed RSA key standing in for Cloudflare Access, and a ready `AppState`.
//! Compiled only with the `testing` feature.

use std::sync::Arc;

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, encode};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    app::AppState,
    auth::{Auth, jwt::AccessVerifier, limiter::RateLimiter},
    blobs::BlobStore,
    crypto::Crypto,
};

pub const TEAM: &str = "test.cloudflareaccess.com";
pub const AUD_API: &str = "aud-api";
pub const AUD_AGENT: &str = "aud-agent";
pub const AUD_ADMIN: &str = "aud-admin";
pub const KID: &str = "test-key";

const PRIVATE: &str = include_str!("../testdata/test-rsa.pem");
const PUBLIC: &str = include_str!("../testdata/test-rsa.pub.pem");
const OTHER_PRIVATE: &str = include_str!("../testdata/other-rsa.pem");

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// Sign arbitrary claims. `key` selects the real test key or an unrelated one (forgery).
pub fn sign_claims(claims: &Value, forged: bool) -> String {
    let pem = if forged { OTHER_PRIVATE } else { PRIVATE };
    let mut h = Header::new(Algorithm::RS256);
    h.kid = Some(KID.into());
    encode(
        &h,
        claims,
        &EncodingKey::from_rsa_pem(pem.as_bytes()).expect("test key"),
    )
    .expect("sign")
}

fn base(aud: &str) -> Value {
    json!({ "iss": format!("https://{TEAM}"), "aud": [aud], "exp": now() + 300, "iat": now() })
}

/// A service-token JWT, as Cloudflare Access issues after a valid `CF-Access-Client-*` pair.
pub fn service_jwt(aud: &str, client_id: &str) -> String {
    let mut c = base(aud);
    c["common_name"] = json!(client_id);
    sign_claims(&c, false)
}

pub fn user_jwt(aud: &str, email: &str) -> String {
    let mut c = base(aud);
    c["email"] = json!(email);
    sign_claims(&c, false)
}

pub fn claims(aud: &str) -> Value {
    base(aud)
}

pub fn auth() -> Arc<Auth> {
    let key = DecodingKey::from_rsa_pem(PUBLIC.as_bytes()).expect("test public key");
    Arc::new(Auth {
        verifier: AccessVerifier::with_keys(&format!("https://{TEAM}"), vec![(KID.into(), key)]),
        aud_api: AUD_API.into(),
        aud_agent: AUD_AGENT.into(),
        aud_admin: AUD_ADMIN.into(),
    })
}

pub async fn state(pool: PgPool) -> AppState {
    let dir = std::env::temp_dir().join(format!("hiver-test-blobs-{}", uuid::Uuid::new_v4()));
    crate::registry::sync(&pool).await.expect("registry sync");
    AppState {
        pool,
        auth: auth(),
        limiter: Arc::new(RateLimiter::default()),
        blobs: Arc::new(BlobStore::new(dir, 1024 * 1024).await.expect("blob dir")),
        crypto: Arc::new(Crypto::new(&[9; 32])),
        lease_secs: 60,
        hub: Default::default(),
        ui_login: true,
    }
}
