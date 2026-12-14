//! Dashboard: server-rendered HTML with htmx. Admin role only (SSO login).
//!
//! Reads are GET fragments. State changes are POSTs that need two more checks on top of auth:
//! our own `Origin`, and the session's `X-CSRF-Token` header.
//! Page script is limited to two same-origin files by CSP. Every dynamic value is HTML-escaped by Askama.

pub mod stats;

use std::{convert::Infallible, time::Duration};

use askama::Template;
use axum::{
    Router,
    extract::{FromRequestParts, Path, Query, State},
    http::{HeaderValue, StatusCode, header, request::Parts},
    response::{
        Html, IntoResponse, Redirect, Response, Sse,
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
    auth::{self, AdminIdentity},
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

/// The dashboard user. With login on: an SSO session. With login off: everyone, as "local" —
/// except requests that came through Cloudflare, which still get the same 401. That keeps a tunnel
/// pointed at this port from exposing the dashboard by mistake.
pub struct UiAdmin {
    pub email: String,
    pub csrf: String,
}

impl FromRequestParts<AppState> for UiAdmin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        if st.ui_login {
            let s = auth::session(parts, st).await?;
            return Ok(UiAdmin {
                email: s.email,
                csrf: s.csrf,
            });
        }
        let via_cloudflare = ["cf-ray", "cf-connecting-ip"]
            .iter()
            .any(|h| parts.headers.contains_key(*h));
        if via_cloudflare {
            return Err(ApiError::unauthorized());
        }
        Ok(UiAdmin {
            email: "local".into(),
            csrf: st.crypto.csrf_token("local"),
        })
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
        let admin = UiAdmin::from_request_parts(parts, st).await?;
        let h = &parts.headers;
        let get = |n: &str| h.get(n).and_then(|v| v.to_str().ok());
        // With login off there is no configured address to trust, so compare with `Host`.
        let origin_ok = if st.ui_login {
            get("origin") == Some(st.auth.public_url.as_str())
        } else {
            matches!((get("origin"), get("host")), (Some(o), Some(host)) if origin_matches(o, host))
        };
        auth::check_csrf(h, origin_ok, &admin.csrf)?;
        Ok(CsrfAdmin(AdminIdentity { email: admin.email }))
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
    signed_in: bool,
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
    admin: Result<UiAdmin, ApiError>,
) -> Result<Response, ApiError> {
    let a = match admin {
        Ok(a) => a,
        Err(e) if st.ui_login && e.status == StatusCode::UNAUTHORIZED => {
            return Ok(Redirect::to("/auth/login").into_response());
        }
        Err(e) => return Err(e),
    };
    Ok(render(&Page {
        csrf: a.csrf,
        email: &a.email,
        states: stats::STATES,
        signed_in: st.ui_login,
    })?
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PanelQuery {
    state: Option<String>,
}

async fn panel(
    State(st): State<AppState>,
    _: UiAdmin,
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
async fn events(_: UiAdmin) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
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
