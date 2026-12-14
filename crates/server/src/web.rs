//! The Angular app from `web/`, served from a folder on disk. Unknown paths are app routes and get
//! `index.html`, which carries a fresh CSP nonce for the styles Angular adds at runtime.

use axum::{
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use tower_http::services::ServeDir;

use crate::{app::AppState, error::ApiError};

const NONCE_SLOT: &str = "__CSP_NONCE__";

/// Paths that belong to the server. An unknown one is a 404, never the app.
const RESERVED: [&str; 4] = ["/v1/", "/auth/", "/oidc/", "/.well-known/"];

pub async fn serve(State(st): State<AppState>, req: Request) -> Response {
    let path = req.uri().path().to_owned();
    let get = matches!(*req.method(), Method::GET | Method::HEAD);
    let Some(dir) = st.web_dir.as_deref().filter(|_| get) else {
        return ApiError::not_found().into_response();
    };
    if RESERVED.iter().any(|p| path.starts_with(p)) {
        return ApiError::not_found().into_response();
    }
    let is_file = path.rsplit('/').next().is_some_and(|n| n.contains('.'));
    if is_file && path != "/index.html" {
        // ServeDir refuses `..` and absolute parts itself.
        let mut res = match ServeDir::new(dir).try_call(req).await {
            Ok(r) => r.into_response(),
            Err(_) => return ApiError::not_found().into_response(),
        };
        // Angular puts a content hash into the names of the files it builds.
        if res.status() == StatusCode::OK && (path.ends_with(".js") || path.ends_with(".woff2")) {
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
        }
        return res;
    }
    let Ok(page) = tokio::fs::read_to_string(dir.join("index.html")).await else {
        return ApiError::not_found().into_response();
    };
    let mut raw = [0u8; 16];
    rand::fill(&mut raw);
    let nonce = hex::encode(raw);
    let csp = format!(
        "default-src 'none'; script-src 'self'; style-src 'self' 'nonce-{nonce}'; font-src 'self'; \
         img-src 'self' data:; connect-src 'self'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'"
    );
    (
        [(header::CONTENT_SECURITY_POLICY, csp)],
        Html(page.replace(NONCE_SLOT, &nonce)),
    )
        .into_response()
}
