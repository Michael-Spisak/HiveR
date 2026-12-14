//! Dashboard: server-rendered HTML with htmx. Admin role only (Access JWT + allow-list).
//!
//! Reads are GET fragments. State changes are POSTs that need two more checks on top of auth:
//! an `Origin` that matches `Host`, and an `X-CSRF-Token` header (HMAC of the admin's email).
//! Page script is limited to two same-origin files by CSP. Every dynamic value is HTML-escaped by Askama.

pub mod stats;

use std::{convert::Infallible, time::Duration};

use askama::Template;
use axum::{
    Router,
    extract::{FromRequestParts, Path, Query, State},
    http::{HeaderValue, StatusCode, header, request::Parts},
    response::{
        Html, IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use serde::Deserialize;
use tokio_stream::{StreamExt, wrappers::IntervalStream};
use tower_http::set_header::SetResponseHeaderLayer;
use uuid::Uuid;

use crate::{
    app::AppState,
    auth::{AdminAuth, AdminIdentity},
    error::ApiError,
    queue::{self, QueueError},
};
use stats::{DeadRow, Health, JobRow, NodeRow, QueueRow, RunningRow, Totals};

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; \
                   base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(page))
        .route("/panel/{name}", get(panel))
        .route("/events", get(events))
        .route("/dlq/{id}/replay", post(replay))
        .route("/dlq/{id}/discard", post(discard))
        .route(
            "/static/htmx.js",
            get(|| {
                asset(
                    include_bytes!("../../assets/htmx.min.js"),
                    "text/javascript",
                )
            }),
        )
        .route(
            "/static/live.js",
            get(|| asset(include_bytes!("../../assets/live.js"), "text/javascript")),
        )
        .route(
            "/static/app.css",
            get(|| asset(include_bytes!("../../assets/app.css"), "text/css")),
        )
        .layer(csp_layer())
}

pub fn csp_layer() -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::overriding(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    )
}

async fn asset(body: &'static [u8], ctype: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, ctype),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        body,
    )
        .into_response()
}

// ------------------------------------------------------------------ who may use the dashboard

/// The dashboard user. With login on: an admin with a valid Access token. With login off: everyone,
/// as "local" — except requests that came through Cloudflare, which still get the same 401. That keeps
/// a tunnel pointed at this port from exposing the dashboard by mistake.
pub struct UiAdmin(pub AdminIdentity);

impl FromRequestParts<AppState> for UiAdmin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        if st.ui_login {
            return AdminAuth::from_request_parts(parts, st)
                .await
                .map(|AdminAuth(a)| UiAdmin(a));
        }
        let via_cloudflare = ["cf-ray", "cf-connecting-ip", "cf-access-jwt-assertion"]
            .iter()
            .any(|h| parts.headers.contains_key(*h));
        if via_cloudflare {
            return Err(ApiError::unauthorized());
        }
        Ok(UiAdmin(AdminIdentity {
            email: "local".into(),
        }))
    }
}

// ------------------------------------------------------------------ CSRF

/// `Origin` must name the same host the request was sent to. A missing or `null` Origin fails.
pub fn origin_matches(origin: &str, host: &str) -> bool {
    let authority = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"));
    authority.is_some_and(|a| !a.is_empty() && a.eq_ignore_ascii_case(host))
}

/// An admin whose request passed the CSRF checks.
pub struct CsrfAdmin(pub AdminIdentity);

impl FromRequestParts<AppState> for CsrfAdmin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        let UiAdmin(admin) = UiAdmin::from_request_parts(parts, st).await?;
        let h = &parts.headers;
        let get = |n: &str| h.get(n).and_then(|v| v.to_str().ok());
        let origin_ok = matches!((get("origin"), get("host")), (Some(o), Some(host)) if origin_matches(o, host));
        let token_ok = get("x-csrf-token").is_some_and(|t| st.crypto.csrf_ok(&admin.email, t));
        if !(origin_ok && token_ok) {
            tracing::warn!(origin_ok, token_ok, admin = %admin.email, "csrf check failed");
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "csrf",
                "request rejected",
            ));
        }
        Ok(CsrfAdmin(admin))
    }
}

// ------------------------------------------------------------------ views

fn db(e: sqlx::Error) -> ApiError {
    QueueError::from(e).into()
}

fn render<T: Template>(t: &T) -> Result<Html<String>, ApiError> {
    t.render().map(Html).map_err(|e| {
        tracing::error!(error = %e, "template failed");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal error",
        )
    })
}

#[derive(Template)]
#[template(path = "page.html")]
struct Page<'a> {
    csrf: String,
    email: &'a str,
    states: [&'static str; 6],
}
#[derive(Template)]
#[template(path = "health.html")]
struct HealthT {
    h: Health,
    oldest: String,
}
#[derive(Template)]
#[template(path = "totals.html")]
struct TotalsT {
    t: Totals,
}
#[derive(Template)]
#[template(path = "nodes.html")]
struct NodesT {
    nodes: Vec<NodeRow>,
}
#[derive(Template)]
#[template(path = "running.html")]
struct RunningT {
    rows: Vec<RunningRow>,
}
#[derive(Template)]
#[template(path = "queues.html")]
struct QueuesT {
    rows: Vec<QueueRow>,
}
#[derive(Template)]
#[template(path = "osruns.html")]
struct OsRunsT {
    rows: Vec<stats::OsRunRow>,
}
#[derive(Template)]
#[template(path = "schedules.html")]
struct SchedulesT {
    rows: Vec<stats::SchedRow>,
}
#[derive(Template)]
#[template(path = "jobs.html")]
struct JobsT {
    rows: Vec<JobRow>,
}
#[derive(Template)]
#[template(path = "dlq.html")]
struct DlqT {
    rows: Vec<DeadRow>,
}

pub async fn page(
    State(st): State<AppState>,
    UiAdmin(a): UiAdmin,
) -> Result<Html<String>, ApiError> {
    render(&Page {
        csrf: st.crypto.csrf_token(&a.email),
        email: &a.email,
        states: stats::STATES,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PanelQuery {
    state: Option<String>,
}

async fn panel(
    State(st): State<AppState>,
    UiAdmin(_): UiAdmin,
    Path(name): Path<String>,
    Query(q): Query<PanelQuery>,
) -> Result<Html<String>, ApiError> {
    let pool = &st.pool;
    match name.as_str() {
        "health" => {
            let h = stats::health(pool).await.map_err(db)?;
            let oldest = stats::ago(h.oldest_pending);
            render(&HealthT { h, oldest })
        }
        "totals" => render(&TotalsT {
            t: stats::totals(pool).await.map_err(db)?,
        }),
        "nodes" => render(&NodesT {
            nodes: stats::nodes(pool).await.map_err(db)?,
        }),
        "running" => render(&RunningT {
            rows: stats::running(pool).await.map_err(db)?,
        }),
        "queues" => render(&QueuesT {
            rows: stats::queues(pool).await.map_err(db)?,
        }),
        "osruns" => render(&OsRunsT {
            rows: stats::os_runs(pool).await.map_err(db)?,
        }),
        "schedules" => render(&SchedulesT {
            rows: stats::schedules(pool).await.map_err(db)?,
        }),
        "dlq" => render(&DlqT {
            rows: stats::dead(pool).await.map_err(db)?,
        }),
        "jobs" => {
            if q.state
                .as_deref()
                .is_some_and(|s| !stats::STATES.contains(&s))
            {
                return Err(ApiError::bad_request("unknown state"));
            }
            render(&JobsT {
                rows: stats::jobs(pool, q.state.as_deref()).await.map_err(db)?,
            })
        }
        _ => Err(ApiError::not_found()),
    }
}

/// A tick every 3 s. Panels refetch themselves. The stream carries no data.
async fn events(
    UiAdmin(_): UiAdmin,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let ticks = IntervalStream::new(tokio::time::interval(Duration::from_secs(3)))
        .map(|_| Ok(Event::default().data("tick")));
    Sse::new(ticks).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn dlq_panel(st: &AppState) -> Result<Html<String>, ApiError> {
    render(&DlqT {
        rows: stats::dead(&st.pool).await.map_err(db)?,
    })
}

async fn replay(
    State(st): State<AppState>,
    CsrfAdmin(a): CsrfAdmin,
    Path(id): Path<Uuid>,
) -> Result<Html<String>, ApiError> {
    queue::replay_dead(&st.pool, id, &a.email).await?;
    dlq_panel(&st).await
}

async fn discard(
    State(st): State<AppState>,
    CsrfAdmin(a): CsrfAdmin,
    Path(id): Path<Uuid>,
) -> Result<Html<String>, ApiError> {
    queue::discard_dead(&st.pool, id, &a.email).await?;
    dlq_panel(&st).await
}

#[cfg(test)]
mod tests {
    use super::origin_matches;

    #[test]
    fn origin_must_match_host() {
        assert!(origin_matches(
            "https://hiver.example.com",
            "hiver.example.com"
        ));
        assert!(origin_matches(
            "https://HIVER.example.com",
            "hiver.example.com"
        ));
        assert!(origin_matches("http://127.0.0.1:8080", "127.0.0.1:8080"));
        for bad in [
            "null",
            "",
            "https://evil.com",
            "https://hiver.example.com.evil.com",
            "https://",
            "hiver.example.com",
            "https://hiver.example.com:444",
        ] {
            assert!(!origin_matches(bad, "hiver.example.com"), "{bad}");
        }
    }
}
