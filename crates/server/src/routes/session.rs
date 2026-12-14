//! Admin sign-in through the SSO (authorization code with PKCE), sign-out, and the two notices the
//! SSO sends back: session ended, account deleted.

use axum::{
    Form, Router,
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    app::AppState,
    auth::{AdminAuth, SESSION_COOKIE, cookie},
    error::ApiError,
    queue::QueueError,
};

const FLOW_COOKIE: &str = "__Host-hiver_flow";
const FLOW_SECS: i64 = 600;
const SESSION_SECS: i64 = 12 * 3600;
const FLOW_AAD: &[u8] = b"oidc-flow";
const LOGOUT_EVENT: &str = "http://schemas.openid.net/event/backchannel-logout";
const DELETED_EVENT: &str = "https://schemas.auth.michael-spisak.com/event/user-deleted";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/auth/login", get(login))
        .route("/auth/callback", get(callback))
        .route("/auth/logout", post(logout))
        .route("/auth/backchannel-logout", post(backchannel_logout))
        .route("/auth/user-deleted", post(user_deleted))
        // Read by the SSO admin page ("Load from app").
        .route(
            "/.well-known/sso-app.json",
            get(|| async {
                axum::Json(json!({ "roles": ["admin"], "description": "Job and AI workers" }))
            }),
        )
        .layer(DefaultBodyLimit::max(16 * 1024))
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn random() -> String {
    let mut b = [0u8; 32];
    rand::fill(&mut b);
    B64.encode(b)
}

fn db(e: sqlx::Error) -> ApiError {
    QueueError::from(e).into()
}

fn set_cookie(name: &str, value: &str, max_age: i64) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{name}={value}; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}"
    ))
    .unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn redirect(to: &str, cookies: &[HeaderValue]) -> Response {
    let mut res = StatusCode::SEE_OTHER.into_response();
    if let Ok(v) = HeaderValue::from_str(to) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    for c in cookies {
        res.headers_mut().append(header::SET_COOKIE, c.clone());
    }
    res
}

/// A failed sign-in, as plain text a person can act on.
fn refused(status: StatusCode, text: &'static str) -> Response {
    (status, text).into_response()
}

#[derive(Serialize, Deserialize)]
struct Flow {
    state: String,
    nonce: String,
    verifier: String,
    exp: i64,
}

async fn login(State(st): State<AppState>) -> Result<Response, ApiError> {
    let flow = Flow {
        state: random(),
        nonce: random(),
        verifier: random(),
        exp: now() + FLOW_SECS,
    };
    let challenge = B64.encode(Sha256::digest(flow.verifier.as_bytes()));
    let a = &st.auth;
    let url = reqwest::Url::parse_with_params(
        &format!("{}/oidc/authorize", a.issuer),
        [
            ("response_type", "code"),
            ("client_id", &a.client_id),
            ("redirect_uri", &format!("{}/auth/callback", a.public_url)),
            ("scope", "openid email profile"),
            ("state", &flow.state),
            ("nonce", &flow.nonce),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    )
    .map_err(|_| ApiError::bad_request("bad SSO address"))?;
    // The flow travels in an encrypted cookie: nothing is stored for people who never sign in.
    let plain = serde_json::to_vec(&flow).map_err(|_| ApiError::bad_request("flow"))?;
    let sealed = hex::encode(st.crypto.encrypt(&plain, FLOW_AAD));
    Ok(redirect(
        url.as_str(),
        &[set_cookie(FLOW_COOKIE, &sealed, FLOW_SECS)],
    ))
}

#[derive(Deserialize)]
struct Callback {
    code: Option<String>,
    state: Option<String>,
}

async fn callback(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<Callback>,
) -> Result<Response, ApiError> {
    const AGAIN: &str = "Sign-in did not complete. Open /auth/login to try again.";
    let flow: Option<Flow> = cookie(&headers, FLOW_COOKIE)
        .and_then(|v| hex::decode(v).ok())
        .and_then(|v| st.crypto.decrypt(&v, FLOW_AAD).ok())
        .and_then(|v| serde_json::from_slice(&v).ok());
    let (Some(flow), Some(code), Some(state)) = (flow, q.code, q.state) else {
        return Ok(refused(StatusCode::BAD_REQUEST, AGAIN));
    };
    if flow.exp < now() || flow.state != state {
        return Ok(refused(StatusCode::BAD_REQUEST, AGAIN));
    }

    let a = &st.auth;
    let failed = |why: String| {
        tracing::warn!(why, "sso sign-in failed");
        refused(StatusCode::BAD_GATEWAY, AGAIN)
    };
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|_| ApiError::bad_request("http client"))?;
    let answer = http
        .post(format!("{}/oidc/token", a.issuer))
        .basic_auth(&a.client_id, Some(&a.client_secret))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &format!("{}/auth/callback", a.public_url)),
            ("code_verifier", &flow.verifier),
        ])
        .send()
        .await
        .and_then(reqwest::Response::error_for_status);
    let body: Value = match answer {
        Ok(r) => match r.json().await {
            Ok(v) => v,
            Err(e) => return Ok(failed(e.without_url().to_string())),
        },
        Err(e) => return Ok(failed(e.without_url().to_string())),
    };
    let claims = match a
        .verifier
        .verify(
            body["id_token"].as_str().unwrap_or_default(),
            &a.client_id,
            "JWT",
        )
        .await
    {
        Ok(c) => c,
        Err(e) => return Ok(failed(e.to_string())),
    };
    let text = |k: &str| claims[k].as_str().unwrap_or_default().to_owned();
    let (sub, sid, email) = (text("sub"), text("sid"), text("email"));
    if text("nonce") != flow.nonce || sub.is_empty() || sid.is_empty() {
        return Ok(failed("nonce, sub or sid".into()));
    }
    if !claims["roles"]
        .as_array()
        .is_some_and(|r| r.iter().any(|v| v == "admin"))
    {
        return Ok(refused(
            StatusCode::FORBIDDEN,
            "Your account has no admin role for HiveR.",
        ));
    }

    let token = random();
    sqlx::query(
        "INSERT INTO admin_sessions (token_hash, sub, sid, email, csrf, expires_at) \
         VALUES ($1, $2, $3, $4, $5, now() + make_interval(secs => $6))",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(&sub)
    .bind(&sid)
    .bind(if email.is_empty() { &sub } else { &email })
    .bind(random())
    .bind(SESSION_SECS as f64)
    .execute(&st.pool)
    .await
    .map_err(db)?;
    Ok(redirect(
        "/ui",
        &[
            set_cookie(SESSION_COOKIE, &token, SESSION_SECS),
            set_cookie(FLOW_COOKIE, "", 0),
        ],
    ))
}

async fn logout(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if let Some(t) = cookie(&headers, SESSION_COOKIE) {
        sqlx::query("DELETE FROM admin_sessions WHERE token_hash = $1")
            .bind(Sha256::digest(t.as_bytes()).to_vec())
            .execute(&st.pool)
            .await
            .map_err(db)?;
    }
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut()
        .insert(header::SET_COOKIE, set_cookie(SESSION_COOKIE, "", 0));
    // htmx follows this; the landing page is public.
    res.headers_mut()
        .insert("hx-redirect", HeaderValue::from_static("/"));
    Ok(res)
}

/// Verify a notice token from the SSO and check it is the expected event.
async fn notice(st: &AppState, token: &str, typ: &str, event: &str) -> Result<Value, ApiError> {
    let c = st
        .auth
        .verifier
        .verify(token, &st.auth.client_id, typ)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, typ, "sso notice refused");
            ApiError::bad_request("invalid token")
        })?;
    if c["events"].get(event).is_none() || c.get("nonce").is_some() {
        return Err(ApiError::bad_request("invalid token"));
    }
    Ok(c)
}

#[derive(Deserialize)]
struct LogoutForm {
    logout_token: String,
}

// Replaying a notice only deletes what is already gone, so `jti` is not remembered.
async fn backchannel_logout(
    State(st): State<AppState>,
    Form(f): Form<LogoutForm>,
) -> Result<StatusCode, ApiError> {
    let c = notice(&st, &f.logout_token, "logout+jwt", LOGOUT_EVENT).await?;
    let (sid, sub) = (c["sid"].as_str(), c["sub"].as_str());
    if sid.is_none() && sub.is_none() {
        return Err(ApiError::bad_request("invalid token"));
    }
    sqlx::query("DELETE FROM admin_sessions WHERE sid = $1 OR ($1::text IS NULL AND sub = $2)")
        .bind(sid)
        .bind(sub)
        .execute(&st.pool)
        .await
        .map_err(db)?;
    Ok(StatusCode::OK)
}

#[derive(Deserialize)]
struct EventForm {
    event_token: String,
}

async fn user_deleted(
    State(st): State<AppState>,
    Form(f): Form<EventForm>,
) -> Result<StatusCode, ApiError> {
    let c = notice(&st, &f.event_token, "secevent+jwt", DELETED_EVENT).await?;
    let sub = c["sub"]
        .as_str()
        .ok_or_else(|| ApiError::bad_request("invalid token"))?;
    sqlx::query("DELETE FROM admin_sessions WHERE sub = $1")
        .bind(sub)
        .execute(&st.pool)
        .await
        .map_err(db)?;
    Ok(StatusCode::OK)
}
