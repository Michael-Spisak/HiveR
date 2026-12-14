//! Public landing page at `/`. Static, no data, no login. Same strict CSP as the dashboard
//! (own CSS file, no script).

use axum::{
    Router,
    http::header,
    response::{Html, IntoResponse},
    routing::get,
};

use crate::{app::AppState, ui::csp_layer};

const PAGE: &str = include_str!("../assets/landing.html");
const CSS: &str = include_str!("../assets/landing.css");

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route(
            "/site/landing.css",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "text/css"),
                        (header::CACHE_CONTROL, "public, max-age=3600"),
                    ],
                    CSS,
                )
                    .into_response()
            }),
        )
        .layer(csp_layer())
}
