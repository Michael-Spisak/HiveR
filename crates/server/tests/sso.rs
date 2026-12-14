//! Admin sign-in, sessions and the SSO's notices. A local fake answers the token endpoint.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, Method, Request, StatusCode},
    routing::post,
};
use hiver_server::{app, testing as t};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

/// What the fake SSO puts into the next ID token.
type Claims = Arc<Mutex<Value>>;

struct X {
    pool: PgPool,
    router: Router,
    issuer: String,
    claims: Claims,
}

async fn token(State(c): State<Claims>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if !headers.contains_key("authorization") {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    let id = t::sign_claims(&c.lock().unwrap(), "JWT", false);
    (StatusCode::OK, Json(json!({ "id_token": id })))
}

async fn setup(pool: PgPool) -> X {
    let claims: Claims = Arc::default();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    let fake = Router::new()
        .route("/oidc/token", post(token))
        .with_state(claims.clone());
    tokio::spawn(async move { axum::serve(l, fake).await.unwrap() });
    let mut state = t::state(pool.clone()).await;
    state.auth = t::auth_for(&issuer);
    X {
        pool,
        router: app::router(state),
        issuer,
        claims,
    }
}

struct R {
    status: StatusCode,
    headers: HeaderMap,
}

impl R {
    fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok()?.split(';').next())
            .find(|v| v.starts_with(name) && !v.ends_with('='))
            .map(str::to_owned)
    }
}

async fn go(x: &X, m: Method, uri: &str, hdrs: &[(&str, &str)], form: Option<String>) -> R {
    let mut b = Request::builder().method(m).uri(uri);
    for (k, v) in hdrs {
        b = b.header(*k, *v);
    }
    let body = form.map_or_else(Body::empty, |f| {
        b = std::mem::take(&mut b).header("content-type", "application/x-www-form-urlencoded");
        Body::from(f)
    });
    let r = x
        .router
        .clone()
        .oneshot(b.body(body).unwrap())
        .await
        .unwrap();
    R {
        status: r.status(),
        headers: r.headers().clone(),
    }
}

fn param(url: &str, name: &str) -> String {
    let u = reqwest::Url::parse(url).unwrap();
    u.query_pairs()
        .find(|p| p.0 == name)
        .map(|p| p.1.into_owned())
        .unwrap_or_else(|| panic!("no {name} in {url}"))
}

/// Start a login, let the fake SSO answer with `roles`, and come back.
async fn sign_in(x: &X, roles: &[&str], change: impl Fn(&mut Value)) -> R {
    let start = go(x, Method::GET, "/auth/login", &[], None).await;
    assert_eq!(start.status, StatusCode::SEE_OTHER);
    let to = start.headers["location"].to_str().unwrap().to_owned();
    assert!(to.starts_with(&format!("{}/oidc/authorize?", x.issuer)));
    assert_eq!(param(&to, "code_challenge_method"), "S256");
    assert_eq!(
        param(&to, "redirect_uri"),
        format!("{}/auth/callback", t::PUBLIC_URL)
    );
    let mut c = t::claims();
    c["iss"] = json!(x.issuer);
    c["sub"] = json!("user-1");
    c["sid"] = json!("sid-1");
    c["email"] = json!("boss@example.com");
    c["nonce"] = json!(param(&to, "nonce"));
    c["roles"] = json!(roles);
    change(&mut c);
    *x.claims.lock().unwrap() = c;
    let flow = start.cookie("__Host-hiver_flow").unwrap();
    let back = format!("/auth/callback?code=abc&state={}", param(&to, "state"));
    go(x, Method::GET, &back, &[("cookie", &flow)], None).await
}

async fn sessions(x: &X) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM admin_sessions")
        .fetch_one(&x.pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn admin_signs_in_uses_the_api_and_signs_out(pool: PgPool) {
    let x = setup(pool).await;
    let done = sign_in(&x, &["admin"], |_| {}).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    assert_eq!(done.headers["location"], "/ui");
    let session = done.cookie("__Host-hiver_session").unwrap();
    let c = [("cookie", session.as_str())];
    assert_eq!(
        go(&x, Method::GET, "/v1/admin/apps", &c, None).await.status,
        StatusCode::OK
    );

    // A change with only the cookie is a forged request.
    let r = go(&x, Method::POST, "/auth/logout", &c, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let csrf: String = sqlx::query_scalar("SELECT csrf FROM admin_sessions")
        .fetch_one(&x.pool)
        .await
        .unwrap();
    let wrong_origin = [
        ("cookie", session.as_str()),
        ("origin", "https://evil.test"),
        ("x-csrf-token", csrf.as_str()),
    ];
    let r = go(&x, Method::POST, "/auth/logout", &wrong_origin, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let good = [
        ("cookie", session.as_str()),
        ("origin", t::PUBLIC_URL),
        ("x-csrf-token", csrf.as_str()),
    ];
    let r = go(&x, Method::POST, "/auth/logout", &good, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        go(&x, Method::GET, "/v1/admin/apps", &c, None).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn sign_in_is_refused_without_the_role_or_with_a_wrong_answer(pool: PgPool) {
    let x = setup(pool).await;
    for roles in [&[][..], &["user"][..]] {
        assert_eq!(
            sign_in(&x, roles, |_| {}).await.status,
            StatusCode::FORBIDDEN
        );
    }
    type Change = fn(&mut Value);
    let bad: [(&str, Change); 4] = [
        ("nonce", |c| c["nonce"] = json!("other")),
        ("audience", |c| c["aud"] = json!("brain")),
        ("issuer", |c| c["iss"] = json!("https://evil.test")),
        ("expired", |c| c["exp"] = json!(1_000_000)),
    ];
    for (name, change) in bad {
        let r = sign_in(&x, &["admin"], change).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{name}");
    }
    // Callback without the flow cookie, or with someone else's state.
    let r = go(&x, Method::GET, "/auth/callback?code=a&state=b", &[], None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let start = go(&x, Method::GET, "/auth/login", &[], None).await;
    let flow = start.cookie("__Host-hiver_flow").unwrap();
    let r = go(
        &x,
        Method::GET,
        "/auth/callback?code=a&state=b",
        &[("cookie", &flow)],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(sessions(&x).await, 0);
}

fn notice(x: &X, typ: &str, event: &str, extra: Value) -> String {
    let mut c = t::claims();
    c["iss"] = json!(x.issuer);
    c["events"] = json!({ event: {} });
    for (k, v) in extra.as_object().unwrap() {
        c[k] = v.clone();
    }
    t::sign_claims(&c, typ, false)
}

#[sqlx::test(migrations = "../../migrations")]
async fn sso_notices_end_sessions_and_only_genuine_ones(pool: PgPool) {
    const LOGOUT: &str = "http://schemas.openid.net/event/backchannel-logout";
    const DELETED: &str = "https://schemas.auth.michael-spisak.com/event/user-deleted";
    let x = setup(pool).await;
    sign_in(&x, &["admin"], |_| {}).await;
    t::session(&x.pool, "other@example.com").await;
    assert_eq!(sessions(&x).await, 2);

    let who = json!({"sub": "user-1", "sid": "sid-1"});
    let send = |path: &'static str, field: &'static str, token: String| {
        let x = &x;
        async move {
            go(x, Method::POST, path, &[], Some(format!("{field}={token}")))
                .await
                .status
        }
    };
    let logout = |token| send("/auth/backchannel-logout", "logout_token", token);
    let deleted = |token| send("/auth/user-deleted", "event_token", token);
    for bad in [
        notice(&x, "JWT", LOGOUT, who.clone()),
        notice(&x, "logout+jwt", DELETED, who.clone()),
        notice(
            &x,
            "logout+jwt",
            LOGOUT,
            json!({"sid": "sid-1", "nonce": "n"}),
        ),
        notice(
            &x,
            "logout+jwt",
            LOGOUT,
            json!({"sid": "sid-1", "aud": "brain"}),
        ),
    ] {
        assert_eq!(logout(bad).await, StatusCode::UNPROCESSABLE_ENTITY);
    }
    assert_eq!(sessions(&x).await, 2);
    assert_eq!(
        logout(notice(&x, "logout+jwt", LOGOUT, who)).await,
        StatusCode::OK
    );
    assert_eq!(sessions(&x).await, 1);
    assert_eq!(
        deleted(notice(
            &x,
            "secevent+jwt",
            DELETED,
            json!({"sub": "other@example.com"})
        ))
        .await,
        StatusCode::OK
    );
    assert_eq!(sessions(&x).await, 0);
}

#[sqlx::test(migrations = "../../migrations")]
async fn expired_sessions_stop_working_and_roles_are_published(pool: PgPool) {
    let x = setup(pool).await;
    let (cookie, _) = t::session(&x.pool, "a@example.com").await;
    let c = [("cookie", cookie.as_str())];
    sqlx::query("UPDATE admin_sessions SET expires_at = now() - interval '1 second'")
        .execute(&x.pool)
        .await
        .unwrap();
    assert_eq!(
        go(&x, Method::GET, "/v1/admin/apps", &c, None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        go(&x, Method::GET, "/.well-known/sso-app.json", &[], None)
            .await
            .status,
        StatusCode::OK
    );
}
