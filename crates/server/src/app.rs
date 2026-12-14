use std::sync::Arc;

use axum::{
    Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderName, HeaderValue},
    routing::get,
};
use sqlx::PgPool;
use tower_http::set_header::SetResponseHeaderLayer;

use crate::{
    auth::{Auth, limiter::RateLimiter},
    blobs::BlobStore,
    crypto::Crypto,
    routes,
};

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub auth: Arc<Auth>,
    pub limiter: Arc<RateLimiter>,
    pub blobs: Arc<BlobStore>,
    pub crypto: Arc<Crypto>,
    pub lease_secs: i32,
    pub hub: crate::ai_hub::Hub,
    /// Dashboard needs an SSO login. `false` is for a local look only.
    pub ui_login: bool,
    /// Archive a new node downloads. `None`: the installer cannot be used.
    pub node_bundle: Option<std::path::PathBuf>,
    /// The built web app. `None`: only the API is served.
    pub web_dir: Option<std::path::PathBuf>,
}

/// JSON bodies are capped at 1 MiB. Blob routes set their own, larger cap.
pub const JSON_LIMIT: usize = 1024 * 1024;

fn header(name: &'static str, value: &'static str) -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::overriding(
        HeaderName::from_static(name),
        HeaderValue::from_static(value),
    )
}

/// The node installer, with this server's address filled in. It holds no secrets.
async fn install_script(State(st): State<AppState>) -> String {
    include_str!("../../../deploy/linux/bootstrap.sh")
        .replace("__SERVER_URL__", &st.auth.public_url)
}

pub fn router(state: AppState) -> Router {
    let blob_limit = usize::try_from(state.blobs.max_bytes).unwrap_or(usize::MAX);
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/install.sh", get(install_script))
        .nest("/v1", routes::app::routes(blob_limit))
        .nest("/v1/ai", routes::ai::routes())
        .nest("/v1/agent", routes::agent::routes(blob_limit))
        .nest("/v1/admin", routes::admin::routes())
        .merge(routes::session::routes())
        .fallback(crate::web::serve)
        .layer(DefaultBodyLimit::max(JSON_LIMIT))
        // Security headers on every response (OWASP API8). No CORS layer: browsers get no cross-origin access.
        .layer(header(
            "strict-transport-security",
            "max-age=31536000; includeSubDomains",
        ))
        .layer(header("x-content-type-options", "nosniff"))
        .layer(header("referrer-policy", "no-referrer"))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("cache-control"),
            HeaderValue::from_static("no-store"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("content-security-policy"),
            HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
        ))
        .layer(header("x-frame-options", "DENY"))
        .with_state(state)
}
