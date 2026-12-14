//! Dashboard: who may read and change what, live data, and serving the web app.

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use hiver_core::keys;
use hiver_server::{app, testing as t};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN: &str = "admin@example.com";

struct X {
    pool: PgPool,
    router: Router,
    app_token: String,
    node_key: String,
    cookie: String,
    csrf: String,
}

async fn setup(pool: PgPool) -> X {
    let mut state = t::state(pool.clone()).await;
    state.web_dir = Some(web_dir());
    let (cookie, csrf) = t::session(&pool, ADMIN).await;
    let _: Uuid = sqlx::query_scalar("INSERT INTO apps (name, sso_client_id, allowed_job_types) VALUES ('app-a','app-a.access','{echo}') RETURNING id").fetch_one(&pool).await.unwrap();
    let nk = keys::generate();
    sqlx::query("INSERT INTO nodes (name, token_prefix, token_hash) VALUES ('node-1',$1,$2)")
        .bind(&nk.prefix)
        .bind(&nk.hash)
        .execute(&pool)
        .await
        .unwrap();
    X {
        pool,
        router: app::router(state),
        app_token: t::app_token("app-a.access"),
        node_key: nk.display,
        cookie,
        csrf,
    }
}

/// A stand-in for the Angular build.
fn web_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("hiver-web-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let page = r#"<!doctype html><app-root ngCspNonce="__CSP_NONCE__"></app-root>"#;
    std::fs::write(dir.join("index.html"), page).unwrap();
    std::fs::write(dir.join("main-ABC.js"), "boot()").unwrap();
    dir
}

struct R {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

async fn go(x: &X, m: Method, uri: &str, hdrs: &[(&str, &str)], body: Option<Value>) -> R {
    let mut b = Request::builder().method(m).uri(uri);
    for (k, v) in hdrs {
        b = b.header(*k, *v);
    }
    let body = body.map_or_else(Body::empty, |v| {
        b = std::mem::take(&mut b).header("content-type", "application/json");
        Body::from(v.to_string())
    });
    let resp = x
        .router
        .clone()
        .oneshot(b.body(body).unwrap())
        .await
        .unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    R {
        status,
        headers,
        body: String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes())
            .into_owned(),
    }
}

fn admin(x: &X) -> Vec<(&str, &str)> {
    vec![("cookie", x.cookie.as_str())]
}

/// Admin request with correct CSRF headers.
fn admin_post(x: &X) -> Vec<(&str, &str)> {
    let mut h = admin(x);
    h.extend([("origin", t::PUBLIC_URL), ("x-csrf-token", &x.csrf)]);
    h
}

/// Dead job (via the real API) plus a node that reported metrics.
async fn seed_dead_job(x: &X, error: &str) -> Uuid {
    let (bearer, idem) = (
        format!("Bearer {}", x.app_token),
        Uuid::new_v4().to_string(),
    );
    let app = [
        ("authorization", bearer.as_str()),
        ("idempotency-key", idem.as_str()),
    ];
    let job: Uuid = go(
        x,
        Method::POST,
        "/v1/jobs",
        &app,
        Some(json!({"job_type": "echo", "params": {}})),
    )
    .await
    .body
    .pipe_json()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    sqlx::query("UPDATE jobs SET max_attempts = 1 WHERE id = $1")
        .bind(job)
        .execute(&x.pool)
        .await
        .unwrap();
    let bearer = format!("Bearer {}", x.node_key);
    let n = [("authorization", bearer.as_str())];
    go(x, Method::POST, "/v1/agent/register", &n, Some(json!({"agent_version": "0.1.0", "os": "linux", "arch": "x86_64", "job_types": ["echo"]}))).await;
    let claim = go(
        x,
        Method::POST,
        "/v1/agent/claim",
        &n,
        Some(json!({"job_types": ["echo"], "free_slots": 1, "wait_secs": 0})),
    )
    .await
    .body
    .pipe_json();
    let lease = claim["jobs"][0]["lease_token"].as_str().unwrap().to_owned();
    let hb = go(x, Method::POST, "/v1/agent/heartbeat", &n, Some(json!({"active_jobs": [{"id": job, "lease_token": lease}], "metrics": {"cpu_pct": 37.0, "ram_total_mb": 16384, "ram_free_mb": 8192, "disk_free_mb": 102400}}))).await;
    assert_eq!(hb.status, StatusCode::OK, "{}", hb.body);
    let f = go(x, Method::POST, &format!("/v1/agent/jobs/{job}/fail"), &n, Some(json!({"lease_token": lease, "kind": "exit_code", "retryable": false, "message": error}))).await;
    assert_eq!(f.status, StatusCode::OK, "{}", f.body);
    job
}

trait PipeJson {
    fn pipe_json(&self) -> Value;
}
impl PipeJson for String {
    fn pipe_json(&self) -> Value {
        serde_json::from_str(self).unwrap_or(Value::Null)
    }
}

const READS: [&str; 7] = [
    "/v1/admin/me",
    "/v1/admin/overview",
    "/v1/admin/recent-jobs",
    "/v1/admin/dead",
    "/v1/admin/node-status",
    "/v1/admin/job-types",
    "/v1/admin/audit",
];

#[sqlx::test(migrations = "../../migrations")]
async fn only_admins_read_the_dashboard(pool: PgPool) {
    let x = setup(pool).await;
    let app = format!("Bearer {}", x.app_token);
    let node = format!("Bearer {}", x.node_key);
    for uri in READS {
        assert_eq!(
            go(&x, Method::GET, uri, &admin(&x), None).await.status,
            StatusCode::OK,
            "{uri}"
        );
        assert_eq!(
            go(&x, Method::GET, uri, &[], None).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
        for who in [&app, &node] {
            let r = go(&x, Method::GET, uri, &[("authorization", who)], None).await;
            assert!(r.status.is_client_error(), "{uri}");
        }
    }
    let me = go(&x, Method::GET, "/v1/admin/me", &admin(&x), None).await;
    let me = me.body.pipe_json();
    assert_eq!(me, json!({ "email": ADMIN, "csrf": x.csrf }));
}

#[sqlx::test(migrations = "../../migrations")]
async fn overview_shows_live_data_and_changes_need_csrf(pool: PgPool) {
    let x = setup(pool).await;
    let job = seed_dead_job(&x, "<script>alert(1)</script>").await;
    let read = async |uri: &str| {
        let r = go(&x, Method::GET, uri, &admin(&x), None).await;
        assert!(
            r.headers["content-type"]
                .to_str()
                .unwrap()
                .starts_with("application/json"),
            "{uri}: data is never sent as markup"
        );
        r.body.pipe_json()
    };
    assert_eq!(read("/v1/admin/overview").await["totals"]["dead"], 1);
    let nodes = read("/v1/admin/node-status").await;
    assert_eq!(nodes[0]["name"], "node-1");
    assert_eq!(nodes[0]["ram_total_mb"], 16384);
    assert_eq!(nodes[0]["online"], true);
    assert_eq!(nodes[0]["schedule"]["mode"], "auto");
    let dead = read("/v1/admin/dead").await;
    assert_eq!(dead[0]["app"], "app-a");
    assert_eq!(
        read("/v1/admin/recent-jobs?state=DEAD").await[0]["state"],
        "DEAD"
    );
    let bad = go(
        &x,
        Method::GET,
        "/v1/admin/recent-jobs?state=x",
        &admin(&x),
        None,
    )
    .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);

    let replay = format!("/v1/admin/dlq/{job}/replay");
    let mut forged = admin(&x);
    forged.push(("origin", "https://evil.test"));
    forged.push(("x-csrf-token", &x.csrf));
    for headers in [admin(&x), forged] {
        let r = go(&x, Method::POST, &replay, &headers, None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    let ok = go(&x, Method::POST, &replay, &admin_post(&x), None).await;
    assert_eq!(ok.status, StatusCode::ACCEPTED, "{}", ok.body);
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_empty_webhook_address_removes_it(pool: PgPool) {
    let x = setup(pool).await;
    let apps = go(&x, Method::GET, "/v1/admin/apps", &admin(&x), None).await;
    let uri = format!(
        "/v1/admin/apps/{}",
        apps.body.pipe_json()[0]["id"].as_str().unwrap()
    );
    sqlx::query("UPDATE apps SET webhook_url = 'https://example.com/hook'")
        .execute(&x.pool)
        .await
        .unwrap();
    let h = admin_post(&x);
    let kept = go(&x, Method::PATCH, &uri, &h, Some(json!({"max_queued": 5}))).await;
    assert_eq!(
        kept.body.pipe_json()["webhook_url"],
        "https://example.com/hook"
    );
    let gone = go(
        &x,
        Method::PATCH,
        &uri,
        &h,
        Some(json!({"webhook_url": ""})),
    )
    .await;
    assert_eq!(
        gone.body.pipe_json()["webhook_url"],
        Value::Null,
        "{}",
        gone.body
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn web_app_is_served_with_a_strict_csp(pool: PgPool) {
    let x = setup(pool).await;
    let mut nonces = Vec::new();
    for path in ["/", "/nodes", "/jobs/dead", "/index.html"] {
        let r = go(&x, Method::GET, path, &[], None).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        let csp = r.headers["content-security-policy"].to_str().unwrap();
        assert!(
            csp.contains("script-src 'self';") && !csp.contains("unsafe"),
            "{csp}"
        );
        let nonce = csp
            .split("'nonce-")
            .nth(1)
            .unwrap()
            .split('\'')
            .next()
            .unwrap();
        assert!(
            r.body.contains(&format!("ngCspNonce=\"{nonce}\"")),
            "{}",
            r.body
        );
        assert_eq!(r.headers["cache-control"], "no-store");
        nonces.push(nonce.to_owned());
    }
    assert_ne!(nonces[0], nonces[1], "a new nonce every time");
    let js = go(&x, Method::GET, "/main-ABC.js", &[], None).await;
    assert_eq!(js.body, "boot()");
    assert!(
        js.headers["cache-control"]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    for missing in [
        "/nope.js",
        "/v1/nope",
        "/auth/nope",
        "/..%2f..%2fetc%2fpasswd.txt",
        "/%2e%2e/Cargo.toml",
    ] {
        let r = go(&x, Method::GET, missing, &[], None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{missing}");
    }
    let post = go(&x, Method::POST, "/nodes", &[], None).await;
    assert_eq!(post.status, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrations = "../../migrations")]
async fn login_can_be_switched_off_only_for_local_requests(pool: PgPool) {
    let mut state = t::state(pool.clone()).await;
    state.ui_login = false;
    let csrf = state.crypto.csrf_token("local");
    let x = X {
        pool,
        router: app::router(state),
        app_token: String::new(),
        node_key: String::new(),
        cookie: String::new(),
        csrf: csrf.clone(),
    };
    let local = ("host", "127.0.0.1:8099");
    let me = go(&x, Method::GET, "/v1/admin/me", &[local], None).await;
    assert_eq!(me.body.pipe_json()["email"], "local");
    // A tunnel, or a name pointed at this machine, is not local.
    for headers in [
        vec![local, ("cf-ray", "x")],
        vec![local, ("cf-connecting-ip", "203.0.113.1")],
        vec![("host", "hiver.test")],
        vec![("host", "evil.test:8099")],
        vec![],
    ] {
        let r = go(&x, Method::GET, "/v1/admin/me", &headers, None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{headers:?}");
    }
    let uri = format!("/v1/admin/dlq/{}", Uuid::new_v4());
    let origin = ("origin", "http://127.0.0.1:8099");
    let no_token = go(&x, Method::DELETE, &uri, &[local, origin], None).await;
    assert_eq!(no_token.status, StatusCode::FORBIDDEN);
    let headers = [local, origin, ("x-csrf-token", csrf.as_str())];
    let ok = go(&x, Method::DELETE, &uri, &headers, None).await;
    assert_ne!(
        ok.status,
        StatusCode::FORBIDDEN,
        "the job just does not exist"
    );
    let jobs = go(&x, Method::GET, "/v1/jobs", &[local], None).await;
    assert_eq!(
        jobs.status,
        StatusCode::UNAUTHORIZED,
        "apps still need a token"
    );
}
