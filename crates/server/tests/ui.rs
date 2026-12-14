//! Dashboard: auth, CSRF, escaping, live data.

use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use hiver_core::keys::{self, KeyKind};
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
    admin_jwt: String,
    app_jwt: String,
    app_key: String,
    node_jwt: String,
    node_key: String,
    csrf: String,
}

async fn setup(pool: PgPool) -> X {
    let state = t::state(pool.clone()).await;
    let csrf = state.crypto.csrf_token(ADMIN);
    let ak = keys::generate(KeyKind::App);
    let app_id: Uuid = sqlx::query_scalar("INSERT INTO apps (name, access_client_id, allowed_job_types) VALUES ('app-a','app-a.access','{echo}') RETURNING id").fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO app_keys (app_id, prefix, key_hash) VALUES ($1,$2,$3)")
        .bind(app_id)
        .bind(&ak.prefix)
        .bind(&ak.hash)
        .execute(&pool)
        .await
        .unwrap();
    let nk = keys::generate(KeyKind::Node);
    sqlx::query("INSERT INTO nodes (name, access_client_id, token_prefix, token_hash) VALUES ('node-1','node-1.access',$1,$2)").bind(&nk.prefix).bind(&nk.hash).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO admin_users (email) VALUES ($1), ('other@example.com')")
        .bind(ADMIN)
        .execute(&pool)
        .await
        .unwrap();
    X {
        pool,
        router: app::router(state),
        admin_jwt: t::user_jwt(t::AUD_ADMIN, ADMIN),
        app_jwt: t::service_jwt(t::AUD_API, "app-a.access"),
        app_key: ak.display,
        node_jwt: t::service_jwt(t::AUD_AGENT, "node-1.access"),
        node_key: nk.display,
        csrf,
    }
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
    vec![("cf-access-jwt-assertion", &x.admin_jwt)]
}

/// Admin request with correct CSRF headers.
fn admin_post(x: &X) -> Vec<(&str, &str)> {
    let mut h = admin(x);
    h.extend([
        ("host", "hiver.test"),
        ("origin", "https://hiver.test"),
        ("x-csrf-token", &x.csrf),
    ]);
    h
}

/// Dead job (via the real API) plus a node that reported metrics.
async fn seed_dead_job(x: &X, error: &str) -> Uuid {
    let app = [
        ("cf-access-jwt-assertion", x.app_jwt.as_str()),
        ("authorization", &format!("Bearer {}", x.app_key)),
        ("idempotency-key", &Uuid::new_v4().to_string()),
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
    let n = [
        ("cf-access-jwt-assertion", x.node_jwt.as_str()),
        ("authorization", bearer.as_str()),
    ];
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

const PANELS: [&str; 9] = [
    "health",
    "totals",
    "nodes",
    "running",
    "queues",
    "dlq",
    "jobs",
    "schedules",
    "osruns",
];

#[sqlx::test(migrations = "../../migrations")]
async fn only_admins_reach_the_dashboard(pool: PgPool) {
    let x = setup(pool).await;
    let bearer_app = format!("Bearer {}", x.app_key);
    let bearer_node = format!("Bearer {}", x.node_key);
    let roles: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("anon", vec![]),
        (
            "app",
            vec![
                ("cf-access-jwt-assertion", &x.app_jwt),
                ("authorization", &bearer_app),
            ],
        ),
        (
            "node",
            vec![
                ("cf-access-jwt-assertion", &x.node_jwt),
                ("authorization", &bearer_node),
            ],
        ),
        ("stranger", vec![]),
    ];
    let stranger = t::user_jwt(t::AUD_ADMIN, "stranger@example.com");
    let mut paths: Vec<(Method, String)> = vec![
        (Method::GET, "/ui".into()),
        (Method::GET, "/ui/".into()),
        (Method::GET, "/ui/events".into()),
    ];
    paths.extend(
        PANELS
            .iter()
            .map(|p| (Method::GET, format!("/ui/panel/{p}"))),
    );
    let id = Uuid::new_v4();
    paths.push((Method::POST, format!("/ui/dlq/{id}/replay")));
    paths.push((Method::POST, format!("/ui/dlq/{id}/discard")));
    for (m, p) in &paths {
        for (role, h) in &roles {
            let mut h = h.clone();
            if *role == "stranger" {
                h.push(("cf-access-jwt-assertion", &stranger));
            }
            assert_eq!(
                go(&x, m.clone(), p, &h, None).await.status,
                StatusCode::UNAUTHORIZED,
                "{m} {p} as {role}"
            );
        }
        if p == "/ui/events" {
            continue; // endless stream: covered by event_stream_sends_ticks
        }
        assert_ne!(
            go(&x, m.clone(), p, &admin_post(&x), None).await.status,
            StatusCode::UNAUTHORIZED,
            "{m} {p} as admin"
        );
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn page_has_strict_csp_and_local_scripts_only(pool: PgPool) {
    let x = setup(pool).await;
    let r = go(&x, Method::GET, "/ui/", &admin(&x), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let csp = r.headers["content-security-policy"].to_str().unwrap();
    assert!(
        csp.contains("script-src 'self'")
            && !csp.contains("unsafe-inline")
            && !csp.contains("unsafe-eval"),
        "{csp}"
    );
    assert!(
        r.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(r.body.contains(&x.csrf) && r.body.contains(ADMIN));
    assert!(
        !r.body.contains("http://") && !r.body.contains("https://"),
        "no external resources"
    );
    assert!(!r.body.contains("<script>"), "no inline script");
    // Assets are served without login, with the same CSP and no sniffing.
    for (p, ct) in [
        ("htmx.js", "text/javascript"),
        ("live.js", "text/javascript"),
        ("app.css", "text/css"),
    ] {
        let a = go(&x, Method::GET, &format!("/ui/static/{p}"), &[], None).await;
        assert_eq!(a.status, StatusCode::OK, "{p}");
        assert_eq!(a.headers["content-type"], ct);
        assert_eq!(a.headers["x-content-type-options"], "nosniff");
        assert!(!a.body.is_empty());
    }
    // The API's own CSP is unchanged.
    let api = go(&x, Method::GET, "/healthz", &[], None).await;
    assert_eq!(
        api.headers["content-security-policy"],
        "default-src 'none'; frame-ancestors 'none'"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn panels_show_live_data_and_escape_it(pool: PgPool) {
    let x = setup(pool).await;
    let evil = "<script>alert(1)</script> & \"quoted\"";
    let job = seed_dead_job(&x, evil).await;
    let get = |p: String| {
        let h = admin(&x);
        let x = &x;
        async move { go(x, Method::GET, &format!("/ui/panel/{p}"), &h, None).await }
    };
    for p in PANELS {
        assert_eq!(get(p.into()).await.status, StatusCode::OK, "{p}");
    }
    let nodes = get("nodes".into()).await.body;
    assert!(
        nodes.contains("node-1")
            && nodes.contains("online")
            && nodes.contains("37%")
            && nodes.contains("8.0 / 16.0 GB free")
            && nodes.contains("100 GB free"),
        "{nodes}"
    );
    let dlq = get("dlq".into()).await.body;
    assert!(dlq.contains(&job.to_string()) && dlq.contains("app-a") && dlq.contains("Replay"));
    assert!(
        !dlq.contains("<script>") && dlq.contains("&lt;script&gt;")
            || dlq.contains("&#60;script&#62;"),
        "error text must be escaped: {dlq}"
    );
    let jobs = get("jobs".into()).await.body;
    assert!(jobs.contains("DEAD") && !jobs.contains("<script>"));
    assert!(
        get("jobs?state=DEAD".into())
            .await
            .body
            .contains(&job.to_string())
    );
    assert!(
        !get("jobs?state=DONE".into())
            .await
            .body
            .contains(&job.to_string())
    );
    assert_eq!(
        get("jobs?state=BOGUS".into()).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(get("nope".into()).await.status, StatusCode::NOT_FOUND);
    let totals = get("totals".into()).await.body;
    assert!(totals.contains("<b>1</b>dead"), "{totals}");
    assert!(get("running".into()).await.body.contains("Nothing running"));
    assert!(get("health".into()).await.body.contains("reaper lag"));

    // Schedules and OS runs. The log line is untrusted node text: it must be escaped.
    let node: Uuid = sqlx::query_scalar("SELECT id FROM nodes")
        .fetch_one(&x.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET mode = 'paused', tz = 'Europe/Prague'")
        .execute(&x.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO os_update_runs (node_id, state, packages, approved_packages, started_by, log_tail) VALUES ($1,'FAILED','[{\"name\":\"curl\"}]','[]','t', 'first\n<img src=x onerror=alert(1)>')").bind(node).execute(&x.pool).await.unwrap();
    let sched = get("schedules".into()).await.body;
    assert!(
        sched.contains("node-1") && sched.contains("paused") && sched.contains("Europe/Prague"),
        "{sched}"
    );
    let os = get("osruns".into()).await.body;
    assert!(
        os.contains("FAILED") && os.contains("node-1") && !os.contains("<img"),
        "{os}"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn state_changes_need_csrf_token_and_matching_origin(pool: PgPool) {
    let x = setup(pool).await;
    let job = seed_dead_job(&x, "boom").await;
    let url = format!("/ui/dlq/{job}/replay");
    let state = || async {
        sqlx::query_scalar::<_, String>("SELECT state FROM jobs WHERE id = $1")
            .bind(job)
            .fetch_one(&x.pool)
            .await
            .unwrap()
    };
    let other = {
        let st = t::state(x.pool.clone()).await;
        st.crypto.csrf_token("other@example.com")
    };
    let j = &x.admin_jwt;
    let bad: Vec<(&str, Vec<(&str, &str)>)> = vec![
        (
            "no token, no origin",
            vec![("cf-access-jwt-assertion", j), ("host", "hiver.test")],
        ),
        (
            "no token",
            vec![
                ("cf-access-jwt-assertion", j),
                ("host", "hiver.test"),
                ("origin", "https://hiver.test"),
            ],
        ),
        (
            "wrong token",
            vec![
                ("cf-access-jwt-assertion", j),
                ("host", "hiver.test"),
                ("origin", "https://hiver.test"),
                ("x-csrf-token", "deadbeef"),
            ],
        ),
        (
            "other admin's token",
            vec![
                ("cf-access-jwt-assertion", j),
                ("host", "hiver.test"),
                ("origin", "https://hiver.test"),
                ("x-csrf-token", &other),
            ],
        ),
        (
            "no origin",
            vec![
                ("cf-access-jwt-assertion", j),
                ("host", "hiver.test"),
                ("x-csrf-token", &x.csrf),
            ],
        ),
        (
            "foreign origin",
            vec![
                ("cf-access-jwt-assertion", j),
                ("host", "hiver.test"),
                ("origin", "https://evil.example"),
                ("x-csrf-token", &x.csrf),
            ],
        ),
        (
            "null origin",
            vec![
                ("cf-access-jwt-assertion", j),
                ("host", "hiver.test"),
                ("origin", "null"),
                ("x-csrf-token", &x.csrf),
            ],
        ),
        (
            "lookalike origin",
            vec![
                ("cf-access-jwt-assertion", j),
                ("host", "hiver.test"),
                ("origin", "https://hiver.test.evil.example"),
                ("x-csrf-token", &x.csrf),
            ],
        ),
    ];
    for (name, h) in bad {
        let r = go(&x, Method::POST, &url, &h, None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{name}");
        assert_eq!(state().await, "DEAD", "{name}: nothing changed");
    }
    // Discard is protected the same way.
    let d = go(
        &x,
        Method::POST,
        &format!("/ui/dlq/{job}/discard"),
        &[("cf-access-jwt-assertion", j), ("host", "hiver.test")],
        None,
    )
    .await;
    assert_eq!(d.status, StatusCode::FORBIDDEN);
    // Good request works, is audited under the admin's name, and returns the refreshed panel.
    let ok = go(&x, Method::POST, &url, &admin_post(&x), None).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(state().await, "PENDING");
    assert!(ok.body.contains("No dead jobs"));
    let who: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor_id = $1 AND action ILIKE '%replay%'",
    )
    .bind(ADMIN)
    .fetch_one(&x.pool)
    .await
    .unwrap();
    assert_eq!(who, 1);
}

#[sqlx::test(migrations = "../../migrations")]
async fn event_stream_sends_ticks(pool: PgPool) {
    let x = setup(pool).await;
    let resp = x
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/ui/events")
                .header("cf-access-jwt-assertion", &x.admin_jwt)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    let mut body = resp.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .expect("a tick within 5 s")
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(frame.data_ref().unwrap()).contains("data: tick"));
}

#[sqlx::test(migrations = "../../migrations")]
async fn landing_page_is_public_and_locked_down(pool: PgPool) {
    let x = setup(pool).await;
    let r = go(&x, Method::GET, "/", &[], None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("HiveR") && r.body.contains("/ui"));
    assert!(
        !r.body.contains("<script") && !r.body.contains("style="),
        "CSP forbids both"
    );
    let csp = r.headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("script-src 'self'") && csp.contains("frame-ancestors 'none'"));
    let css = go(&x, Method::GET, "/site/landing.css", &[], None).await;
    assert_eq!(
        (css.status, css.headers["content-type"].to_str().unwrap()),
        (StatusCode::OK, "text/css")
    );
    // It exposes no data and opens nothing else.
    assert_eq!(
        go(&x, Method::GET, "/ui/panel/nodes", &[], None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn dashboard_login_can_be_switched_off_but_cloudflare_traffic_is_still_refused(pool: PgPool) {
    let mut state = t::state(pool.clone()).await;
    state.ui_login = false;
    let csrf = state.crypto.csrf_token("local");
    let x = X {
        pool,
        router: app::router(state),
        admin_jwt: String::new(),
        app_jwt: t::service_jwt(t::AUD_API, "app-a.access"),
        app_key: String::new(),
        node_jwt: String::new(),
        node_key: String::new(),
        csrf: csrf.clone(),
    };
    // No login needed.
    for p in ["/ui", "/ui/", "/ui/panel/nodes", "/ui/panel/osruns"] {
        assert_eq!(
            go(&x, Method::GET, p, &[], None).await.status,
            StatusCode::OK,
            "{p}"
        );
    }
    // A request that came through Cloudflare is not served: a tunnel must not expose this.
    for h in ["cf-ray", "cf-connecting-ip", "cf-access-jwt-assertion"] {
        assert_eq!(
            go(&x, Method::GET, "/ui/panel/nodes", &[(h, "x")], None)
                .await
                .status,
            StatusCode::UNAUTHORIZED,
            "{h}"
        );
    }
    // Changes still need Origin and the CSRF token (the identity is "local").
    let id = Uuid::new_v4();
    let uri = format!("/ui/dlq/{id}/discard");
    let no_token = go(
        &x,
        Method::POST,
        &uri,
        &[("host", "hiver.test"), ("origin", "http://hiver.test")],
        None,
    )
    .await;
    assert_eq!(no_token.status, StatusCode::FORBIDDEN);
    let ok = go(
        &x,
        Method::POST,
        &uri,
        &[
            ("host", "hiver.test"),
            ("origin", "http://hiver.test"),
            ("x-csrf-token", &csrf),
        ],
        None,
    )
    .await;
    assert_ne!(
        ok.status,
        StatusCode::FORBIDDEN,
        "csrf passes; the job just does not exist"
    );
    // The API and admin routes keep their own login.
    assert_eq!(
        go(&x, Method::GET, "/v1/admin/os-runs", &[], None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        go(&x, Method::GET, "/v1/jobs", &[], None).await.status,
        StatusCode::UNAUTHORIZED
    );
}
