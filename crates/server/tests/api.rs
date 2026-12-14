//! HTTP-level tests: authentication, role separation, tenant isolation, input limits, flows.
//! A fake SSO key signs the service tokens. Requests go through the real router.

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

const ADMIN_EMAIL: &str = "admin@example.com";

#[derive(Clone)]
struct Creds {
    bearer: Option<String>,
}

struct Ctx {
    pool: PgPool,
    router: Router,
    app_a: Creds,
    app_b: Creds,
    node: Creds,
    admin: Creds,
    app_a_id: Uuid,
    node_id: Uuid,
}

async fn make_app(pool: &PgPool, name: &str) -> (Uuid, Creds) {
    let id: Uuid = sqlx::query_scalar("INSERT INTO apps (name, sso_client_id, allowed_job_types) VALUES ($1, $2, '{echo}') RETURNING id")
        .bind(name)
        .bind(format!("{name}.access"))
        .fetch_one(pool)
        .await
        .unwrap();
    (
        id,
        Creds {
            bearer: Some(t::app_token(&format!("{name}.access"))),
        },
    )
}

async fn setup(pool: PgPool) -> Ctx {
    let state = t::state(pool.clone()).await;
    let (app_a_id, app_a) = make_app(&pool, "app-a").await;
    let (_, app_b) = make_app(&pool, "app-b").await;
    let nk = keys::generate();
    let node_id: Uuid = sqlx::query_scalar(
        "INSERT INTO nodes (name, token_prefix, token_hash) VALUES ('node-1', $1, $2) RETURNING id",
    )
    .bind(&nk.prefix)
    .bind(&nk.hash)
    .fetch_one(&pool)
    .await
    .unwrap();
    Ctx {
        router: app::router(state),
        pool,
        app_a,
        app_b,
        node: Creds {
            bearer: Some(nk.display),
        },
        admin: Creds {
            bearer: Some(t::admin_token(ADMIN_EMAIL)),
        },
        app_a_id,
        node_id,
    }
}

struct Resp {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

fn build(
    method: &Method,
    uri: &str,
    c: Option<&Creds>,
    extra: &[(&str, &str)],
    body: Body,
    ctype: bool,
) -> Request<Body> {
    let mut b = Request::builder().method(method.clone()).uri(uri);
    if let Some(k) = c.and_then(|c| c.bearer.as_ref()) {
        b = b.header("authorization", format!("Bearer {k}"));
    }
    if ctype {
        b = b.header("content-type", "application/json");
    }
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    b.body(body).unwrap()
}

async fn send(r: &Router, req: Request<Body>) -> Resp {
    let resp = r.clone().oneshot(req).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    Resp {
        status,
        headers,
        body: resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    }
}

async fn call(
    r: &Router,
    m: Method,
    uri: &str,
    c: Option<&Creds>,
    extra: &[(&str, &str)],
    body: Option<Value>,
) -> Resp {
    let b = body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    send(r, build(&m, uri, c, extra, b, true)).await
}

fn idem(k: &str) -> [(&str, &str); 1] {
    [("idempotency-key", k)]
}

async fn create_job(x: &Ctx, who: &Creds, key: &str, params: Value) -> Resp {
    call(
        &x.router,
        Method::POST,
        "/v1/jobs",
        Some(who),
        &idem(key),
        Some(json!({"job_type": "echo", "params": params})),
    )
    .await
}

// ------------------------------------------------------------------ role matrix

#[sqlx::test(migrations = "../../migrations")]
async fn every_route_rejects_every_wrong_role(pool: PgPool) {
    let x = setup(pool).await;
    let id = Uuid::new_v4();
    // (method, path, role that may call it)
    let routes: Vec<(Method, String, &str)> = vec![
        (Method::POST, "/v1/jobs".into(), "app"),
        (Method::GET, "/v1/jobs".into(), "app"),
        (Method::GET, format!("/v1/jobs/{id}"), "app"),
        (Method::POST, format!("/v1/jobs/{id}/cancel"), "app"),
        (Method::GET, "/v1/job-types".into(), "app"),
        (Method::POST, "/v1/blobs".into(), "app"),
        (Method::GET, format!("/v1/blobs/{id}"), "app"),
        (Method::POST, "/v1/agent/register".into(), "node"),
        (Method::POST, "/v1/agent/claim".into(), "node"),
        (Method::POST, "/v1/agent/heartbeat".into(), "node"),
        (
            Method::POST,
            format!("/v1/agent/jobs/{id}/complete"),
            "node",
        ),
        (Method::POST, format!("/v1/agent/jobs/{id}/fail"), "node"),
        (Method::POST, format!("/v1/agent/jobs/{id}/blobs"), "node"),
        (
            Method::GET,
            format!("/v1/agent/jobs/{id}/inputs/{id}"),
            "node",
        ),
        (Method::POST, "/v1/admin/apps".into(), "admin"),
        (Method::GET, "/v1/admin/apps".into(), "admin"),
        (Method::PATCH, format!("/v1/admin/apps/{id}"), "admin"),
        (
            Method::POST,
            format!("/v1/admin/apps/{id}/webhook-secret"),
            "admin",
        ),
        (Method::POST, "/v1/admin/nodes".into(), "admin"),
        (Method::GET, "/v1/admin/nodes".into(), "admin"),
        (Method::POST, format!("/v1/admin/nodes/{id}/token"), "admin"),
        (Method::DELETE, format!("/v1/admin/nodes/{id}"), "admin"),
        (Method::GET, "/v1/admin/jobs".into(), "admin"),
        (Method::GET, "/v1/admin/dlq".into(), "admin"),
        (Method::POST, format!("/v1/admin/dlq/{id}/replay"), "admin"),
        (Method::DELETE, format!("/v1/admin/dlq/{id}"), "admin"),
        (Method::PATCH, "/v1/admin/job-types/echo".into(), "admin"),
        (Method::GET, "/v1/admin/audit".into(), "admin"),
    ];
    let roles = [("app", &x.app_a), ("node", &x.node), ("admin", &x.admin)];
    let mut sent = 0;
    for (m, path, owner) in &routes {
        let anon = call(&x.router, m.clone(), path, None, &[], None).await;
        assert_eq!(
            anon.status,
            StatusCode::UNAUTHORIZED,
            "{m} {path} without credentials"
        );
        for (role, creds) in roles {
            sent += 1;
            let from = format!("198.51.{}.{}", sent / 250, sent % 250);
            let r = call(
                &x.router,
                m.clone(),
                path,
                Some(creds),
                &[
                    ("x-lease-token", &id.to_string()),
                    ("cf-connecting-ip", &from),
                ],
                Some(json!({})),
            )
            .await;
            if role == *owner {
                assert_ne!(
                    r.status,
                    StatusCode::UNAUTHORIZED,
                    "{m} {path} must accept {role}"
                );
            } else {
                // A valid SSO token of the other kind lacks the scope (403). Anything else is 401.
                let sso = role != "node" && *owner != "node";
                let want = if sso {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::UNAUTHORIZED
                };
                assert_eq!(r.status, want, "{m} {path} must reject {role}");
            }
        }
    }
}

// ------------------------------------------------------------------ 401 cases

#[sqlx::test(migrations = "../../migrations")]
async fn every_bad_credential_gets_the_same_401(pool: PgPool) {
    let x = setup(pool).await;
    let with = |bearer: String| Creds {
        bearer: Some(bearer),
    };
    let signed = |f: &dyn Fn(&mut Value)| {
        let mut c = t::service_claims("app-a.access", "hiver:jobs");
        f(&mut c);
        t::sign_claims(&c, "at+jwt", false)
    };
    let good = t::service_claims("app-a.access", "hiver:jobs");

    let cases: Vec<(&str, Creds)> = vec![
        ("no header", Creds { bearer: None }),
        ("garbage", with("not.a.jwt".into())),
        ("empty", with(String::new())),
        ("expired", with(signed(&|c| c["exp"] = json!(1_000_000)))),
        (
            "wrong issuer",
            with(signed(&|c| c["iss"] = json!("https://evil.test"))),
        ),
        (
            "no exp",
            with(signed(&|c| {
                c.as_object_mut().unwrap().remove("exp");
            })),
        ),
        (
            "forged signature",
            with(t::sign_claims(&good, "at+jwt", true)),
        ),
        (
            "token for another system",
            with(signed(&|c| c["aud"] = json!("brain"))),
        ),
        ("an ID token", with(t::sign_claims(&good, "JWT", false))),
        (
            "a logout token",
            with(t::sign_claims(&good, "logout+jwt", false)),
        ),
        (
            "a person's access token",
            with(signed(&|c| c["sub"] = json!(Uuid::new_v4()))),
        ),
        ("unknown client", with(t::app_token("nobody"))),
        ("node token", x.node.clone()),
    ];
    for (i, (name, c)) in cases.into_iter().enumerate() {
        // A fresh source address each time, so the failure limit stays out of this test.
        let from = format!("198.51.100.{i}");
        let ip = [("cf-connecting-ip", from.as_str())];
        let r = call(&x.router, Method::GET, "/v1/jobs", Some(&c), &ip, None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{name}");
        assert_eq!(
            r.json()["code"],
            "unauthorized",
            "{name}: same body for every failure"
        );
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn scopes_separate_jobs_ai_and_admin(pool: PgPool) {
    let x = setup(pool).await;
    let only = |scope: &str| Creds {
        bearer: Some(t::service_token("app-a.access", scope)),
    };
    for (scope, uri) in [
        ("hiver:ai", "/v1/jobs"),
        ("hiver:jobs", "/v1/admin/apps"),
        ("hiver:jobs hiver:ai", "/v1/admin/apps"),
    ] {
        let r = call(&x.router, Method::GET, uri, Some(&only(scope)), &[], None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{scope} on {uri}");
    }
    let chat = json!({"model":"m","messages":[{"role":"user","content":"hi"}]});
    let r = call(
        &x.router,
        Method::POST,
        "/v1/ai/chat/completions",
        Some(&only("hiver:jobs")),
        &[],
        Some(chat),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // An admin token is not an app token, even for a registered app's client.
    let r = call(
        &x.router,
        Method::GET,
        "/v1/jobs",
        Some(&x.admin),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[sqlx::test(migrations = "../../migrations")]
async fn repeated_failures_from_one_address_are_slowed(pool: PgPool) {
    let x = setup(pool).await;
    let bad = Creds {
        bearer: Some("nope".into()),
    };
    let from = [("cf-connecting-ip", "203.0.113.9")];
    let mut last = StatusCode::OK;
    for _ in 0..40 {
        last = call(&x.router, Method::GET, "/v1/jobs", Some(&bad), &from, None)
            .await
            .status;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    // Another address is not affected.
    let r = call(
        &x.router,
        Method::GET,
        "/v1/jobs",
        Some(&x.app_a),
        &[("cf-connecting-ip", "203.0.113.10")],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[sqlx::test(migrations = "../../migrations")]
async fn disabled_app_and_revoked_credentials_fail_at_once(pool: PgPool) {
    let x = setup(pool).await;
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            "/v1/jobs",
            Some(&x.app_a),
            &[],
            None
        )
        .await
        .status,
        StatusCode::OK
    );
    sqlx::query("UPDATE apps SET enabled = false WHERE id = $1")
        .bind(x.app_a_id)
        .execute(&x.pool)
        .await
        .unwrap();
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            "/v1/jobs",
            Some(&x.app_a),
            &[],
            None
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED,
        "disabled app"
    );

    assert_eq!(
        call(
            &x.router,
            Method::POST,
            "/v1/agent/claim",
            Some(&x.node),
            &[],
            Some(json!({"job_types": [], "free_slots": 0, "wait_secs": 0}))
        )
        .await
        .status,
        StatusCode::OK
    );
    sqlx::query("UPDATE nodes SET revoked_at = now() WHERE id = $1")
        .bind(x.node_id)
        .execute(&x.pool)
        .await
        .unwrap();
    assert_eq!(
        call(
            &x.router,
            Method::POST,
            "/v1/agent/claim",
            Some(&x.node),
            &[],
            Some(json!({"job_types": [], "free_slots": 0, "wait_secs": 0}))
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED,
        "revoked node"
    );

    sqlx::query(
        "UPDATE apps SET enabled = false WHERE id = (SELECT id FROM apps WHERE name = 'app-b')",
    )
    .execute(&x.pool)
    .await
    .unwrap();
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            "/v1/jobs",
            Some(&x.app_b),
            &[],
            None
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED,
        "disabled app"
    );
}

// ------------------------------------------------------------------ tenant isolation

#[sqlx::test(migrations = "../../migrations")]
async fn app_cannot_touch_another_apps_jobs_or_blobs(pool: PgPool) {
    let x = setup(pool).await;
    let created = create_job(&x, &x.app_a, "k1", json!({"hello": "a"})).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let job = created.json()["id"].as_str().unwrap().to_owned();

    let up = send(
        &x.router,
        build(
            &Method::POST,
            "/v1/blobs",
            Some(&x.app_a),
            &[("content-length", "3")],
            Body::from("abc"),
            false,
        ),
    )
    .await;
    assert_eq!(
        up.status,
        StatusCode::CREATED,
        "{:?}",
        String::from_utf8_lossy(&up.body)
    );
    let blob = up.json()["id"].as_str().unwrap().to_owned();

    // Owner can read.
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            &format!("/v1/jobs/{job}"),
            Some(&x.app_a),
            &[],
            None
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            &format!("/v1/blobs/{blob}"),
            Some(&x.app_a),
            &[],
            None
        )
        .await
        .body,
        b"abc"
    );
    // Other app: 404 everywhere, same as a missing id.
    for (m, p) in [
        (Method::GET, format!("/v1/jobs/{job}")),
        (Method::POST, format!("/v1/jobs/{job}/cancel")),
        (Method::GET, format!("/v1/blobs/{blob}")),
    ] {
        let r = call(&x.router, m.clone(), &p, Some(&x.app_b), &[], None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{m} {p}");
        let missing = call(
            &x.router,
            m,
            &p.replace(&job, &Uuid::new_v4().to_string())
                .replace(&blob, &Uuid::new_v4().to_string()),
            Some(&x.app_b),
            &[],
            None,
        )
        .await;
        assert_eq!(r.json()["detail"], missing.json()["detail"]);
    }
    let list = call(
        &x.router,
        Method::GET,
        "/v1/jobs",
        Some(&x.app_b),
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(list["jobs"].as_array().unwrap().len(), 0);
    // B cannot attach A's blob as a job input.
    let r = create_job(&x, &x.app_b, "k2", json!({"blob_id": blob})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Idempotency keys are per app.
    assert_eq!(
        create_job(&x, &x.app_b, "k1", json!({"hello": "b"}))
            .await
            .status,
        StatusCode::CREATED
    );
    // The job is still PENDING: B's cancel did nothing.
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            &format!("/v1/jobs/{job}"),
            Some(&x.app_a),
            &[],
            None
        )
        .await
        .json()["state"],
        "PENDING"
    );
}

// ------------------------------------------------------------------ input handling

#[sqlx::test(migrations = "../../migrations")]
async fn strict_input_and_limits(pool: PgPool) {
    let x = setup(pool).await;
    let post = |body: Value, key: Option<&'static str>| {
        let (r, c) = (x.router.clone(), x.app_a.clone());
        let body = body.to_string();
        async move {
            let extra: Vec<(&str, &str)> =
                key.map(|k| ("idempotency-key", k)).into_iter().collect();
            send(
                &r,
                build(
                    &Method::POST,
                    "/v1/jobs",
                    Some(&c),
                    &extra,
                    Body::from(body),
                    true,
                ),
            )
            .await
        }
    };
    // Unknown top-level field.
    assert_eq!(
        post(
            json!({"job_type": "echo", "params": {}, "admin": true}),
            Some("a")
        )
        .await
        .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Unknown params field, wrong type, out of range.
    for params in [
        json!({"cmd": "x"}),
        json!({"sleep": "5"}),
        json!({"sleep": 9999}),
        json!([1]),
    ] {
        let r = post(json!({"job_type": "echo", "params": params}), Some("b")).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{params}");
        assert_eq!(r.json()["code"], "invalid_params");
    }
    // Missing or bad idempotency key.
    assert_eq!(
        post(json!({"job_type": "echo"}), None).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        post(json!({"job_type": "echo"}), Some("has space"))
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Unknown job type; job type the app may not use.
    assert_eq!(
        post(json!({"job_type": "shell"}), Some("c")).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    sqlx::query("UPDATE apps SET allowed_job_types = '{}' WHERE id = $1")
        .bind(x.app_a_id)
        .execute(&x.pool)
        .await
        .unwrap();
    assert_eq!(
        post(json!({"job_type": "echo"}), Some("d")).await.status,
        StatusCode::FORBIDDEN
    );
    // Priority out of range.
    sqlx::query("UPDATE apps SET allowed_job_types = '{echo}' WHERE id = $1")
        .bind(x.app_a_id)
        .execute(&x.pool)
        .await
        .unwrap();
    assert_eq!(
        post(json!({"job_type": "echo", "priority": 12}), Some("e"))
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // 2 MiB JSON body.
    let big = json!({"job_type": "echo", "params": {"hello": "x".repeat(2 * 1024 * 1024)}});
    assert_eq!(
        post(big, Some("f")).await.status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // Not JSON.
    let r = send(
        &x.router,
        build(
            &Method::POST,
            "/v1/jobs",
            Some(&x.app_a),
            &[("idempotency-key", "g")],
            Body::from("{nope"),
            true,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Wrong content type.
    let r = send(
        &x.router,
        build(
            &Method::POST,
            "/v1/jobs",
            Some(&x.app_a),
            &[("idempotency-key", "h")],
            Body::from("{}"),
            false,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    // Bad list query.
    for q in ["state=BOGUS", "cursor=zzz", "extra=1"] {
        let r = call(
            &x.router,
            Method::GET,
            &format!("/v1/jobs?{q}"),
            Some(&x.app_a),
            &[],
            None,
        )
        .await;
        assert!(r.status.is_client_error(), "{q}: {}", r.status);
    }
    // Blob over the cap (1 MiB in tests): by header and by body.
    let r = send(
        &x.router,
        build(
            &Method::POST,
            "/v1/blobs",
            Some(&x.app_a),
            &[("content-length", "2000000")],
            Body::from(vec![0u8; 2_000_000]),
            false,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    let r = send(
        &x.router,
        build(
            &Method::POST,
            "/v1/blobs",
            Some(&x.app_a),
            &[],
            Body::from("abc"),
            false,
        ),
    )
    .await;
    assert!(
        r.status == StatusCode::LENGTH_REQUIRED || r.status == StatusCode::CREATED,
        "{}",
        r.status
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn idempotent_create_and_conflict(pool: PgPool) {
    let x = setup(pool).await;
    let a = create_job(&x, &x.app_a, "same", json!({"hello": "x", "sleep": 1})).await;
    assert_eq!(a.status, StatusCode::CREATED);
    let b = create_job(&x, &x.app_a, "same", json!({"sleep": 1, "hello": "x"})).await;
    assert_eq!(b.status, StatusCode::OK, "same body, other key order");
    assert_eq!(a.json()["id"], b.json()["id"]);
    let c = create_job(&x, &x.app_a, "same", json!({"hello": "y"})).await;
    assert_eq!(c.status, StatusCode::CONFLICT);
}

#[sqlx::test(migrations = "../../migrations")]
async fn rate_limit_and_headers(pool: PgPool) {
    let x = setup(pool).await;
    sqlx::query("UPDATE apps SET rate_per_sec = 1 WHERE id = $1")
        .bind(x.app_a_id)
        .execute(&x.pool)
        .await
        .unwrap();
    let mut codes = vec![];
    for _ in 0..6 {
        codes.push(
            call(
                &x.router,
                Method::GET,
                "/v1/jobs",
                Some(&x.app_a),
                &[],
                None,
            )
            .await
            .status,
        );
    }
    assert!(codes.contains(&StatusCode::TOO_MANY_REQUESTS), "{codes:?}");
    assert_eq!(codes[0], StatusCode::OK);
    // Another app is not affected.
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            "/v1/jobs",
            Some(&x.app_b),
            &[],
            None
        )
        .await
        .status,
        StatusCode::OK
    );

    let r = call(&x.router, Method::GET, "/healthz", None, &[], None).await;
    for (h, v) in [
        (
            "strict-transport-security",
            "max-age=31536000; includeSubDomains",
        ),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
        ("x-frame-options", "DENY"),
    ] {
        assert_eq!(
            r.headers.get(h).and_then(|v| v.to_str().ok()),
            Some(v),
            "{h}"
        );
    }
    assert!(r.headers.get("content-security-policy").is_some());
    assert!(r.headers.get("access-control-allow-origin").is_none());
    let denied = call(&x.router, Method::GET, "/v1/jobs", None, &[], None).await;
    assert!(
        denied.headers.get("x-content-type-options").is_some(),
        "error responses carry them too"
    );
    assert!(
        !String::from_utf8_lossy(&denied.body).contains("jwt"),
        "no detail about why"
    );
}

// ------------------------------------------------------------------ full flow over HTTP

#[sqlx::test(migrations = "../../migrations")]
async fn lifecycle_with_blobs_over_http(pool: PgPool) {
    let x = setup(pool).await;
    let n = &x.node;
    let reg = call(&x.router, Method::POST, "/v1/agent/register", Some(n), &[], Some(json!({"agent_version": "0.1.0", "os": "linux", "arch": "x86_64", "cpu_cores": 4, "job_types": ["echo", "nope"]}))).await;
    assert_eq!(
        reg.status,
        StatusCode::OK,
        "{:?}",
        String::from_utf8_lossy(&reg.body)
    );
    assert_eq!(reg.json()["accepted_job_types"], json!(["echo"]));
    assert_eq!(reg.json()["lease_secs"], 60);

    // App uploads an input and creates a job that uses it.
    let up = send(
        &x.router,
        build(
            &Method::POST,
            "/v1/blobs",
            Some(&x.app_a),
            &[("content-length", "5")],
            Body::from("input"),
            false,
        ),
    )
    .await;
    let input = up.json()["id"].as_str().unwrap().to_owned();
    let job = create_job(
        &x,
        &x.app_a,
        "life",
        json!({"hello": "hi", "blob_id": input}),
    )
    .await;
    assert_eq!(job.status, StatusCode::CREATED);
    let job_id = job.json()["id"].as_str().unwrap().to_owned();
    assert!(
        job.json().get("lease_token").is_none() && job.json().get("node_id").is_none(),
        "no internals in the app view"
    );

    // Claim. Only types the node registered are served.
    let none = call(
        &x.router,
        Method::POST,
        "/v1/agent/claim",
        Some(n),
        &[],
        Some(json!({"job_types": ["other"], "free_slots": 1, "wait_secs": 0})),
    )
    .await;
    assert_eq!(none.json()["jobs"].as_array().unwrap().len(), 0);
    let claim = call(
        &x.router,
        Method::POST,
        "/v1/agent/claim",
        Some(n),
        &[],
        Some(json!({"job_types": ["echo"], "free_slots": 1, "wait_secs": 0})),
    )
    .await;
    let c = &claim.json()["jobs"][0];
    assert_eq!(c["id"], job_id.as_str());
    assert_eq!(c["inputs"][0]["blob_id"], input.as_str());
    let lease = c["lease_token"].as_str().unwrap().to_owned();

    // Input download needs the lease; a wrong lease is refused.
    let dl = format!("/v1/agent/jobs/{job_id}/inputs/{input}");
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            &dl,
            Some(n),
            &[("x-lease-token", &Uuid::new_v4().to_string())],
            None
        )
        .await
        .status,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(&x.router, Method::GET, &dl, Some(n), &[], None)
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "lease header required"
    );
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            &dl,
            Some(n),
            &[("x-lease-token", &lease)],
            None
        )
        .await
        .body,
        b"input"
    );
    // A blob that is not an input of this job is not reachable through it.
    let other = Uuid::new_v4();
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            &format!("/v1/agent/jobs/{job_id}/inputs/{other}"),
            Some(n),
            &[("x-lease-token", &lease)],
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    // Heartbeat, output upload, complete.
    let hb = call(
        &x.router,
        Method::POST,
        "/v1/agent/heartbeat",
        Some(n),
        &[],
        Some(json!({"active_jobs": [{"id": job_id, "lease_token": lease}]})),
    )
    .await;
    assert_eq!(hb.json()["extended"].as_array().unwrap().len(), 1);
    let out = send(
        &x.router,
        build(
            &Method::POST,
            &format!("/v1/agent/jobs/{job_id}/blobs"),
            Some(n),
            &[("x-lease-token", &lease), ("x-blob-name", "out.txt")],
            Body::from("output!"),
            false,
        ),
    )
    .await;
    assert_eq!(
        out.status,
        StatusCode::CREATED,
        "{:?}",
        String::from_utf8_lossy(&out.body)
    );
    let out_id = out.json()["id"].as_str().unwrap().to_owned();
    let done = call(
        &x.router,
        Method::POST,
        &format!("/v1/agent/jobs/{job_id}/complete"),
        Some(n),
        &[],
        Some(json!({"lease_token": lease, "result": {"ok": true}, "output_blobs": [out_id]})),
    )
    .await;
    assert_eq!(
        done.status,
        StatusCode::OK,
        "{:?}",
        String::from_utf8_lossy(&done.body)
    );

    let view = call(
        &x.router,
        Method::GET,
        &format!("/v1/jobs/{job_id}"),
        Some(&x.app_a),
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(view["state"], "DONE");
    assert_eq!(view["result"], json!({"ok": true}));
    assert_eq!(view["output_blobs"][0]["id"], out_id.as_str());
    assert_eq!(view["output_blobs"][0]["size"], 7);
    assert_eq!(view["output_blobs"][0]["name"], "out.txt");
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            &format!("/v1/blobs/{out_id}"),
            Some(&x.app_a),
            &[],
            None
        )
        .await
        .body,
        b"output!"
    );
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            &format!("/v1/blobs/{out_id}"),
            Some(&x.app_b),
            &[],
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    // Late result with the old lease is rejected.
    let late = call(
        &x.router,
        Method::POST,
        &format!("/v1/agent/jobs/{job_id}/complete"),
        Some(n),
        &[],
        Some(json!({"lease_token": lease, "result": {}})),
    )
    .await;
    assert_eq!(late.status, StatusCode::CONFLICT);

    // Only the owning app can purge. Job, input and output are gone at once, files included.
    let files: Vec<String> = sqlx::query_scalar("SELECT rel_path FROM blobs")
        .fetch_all(&x.pool)
        .await
        .unwrap();
    assert_eq!(files.len(), 2);
    let path = format!("/v1/jobs/{job_id}");
    let theirs = call(&x.router, Method::DELETE, &path, Some(&x.app_b), &[], None).await;
    assert_eq!(theirs.status, StatusCode::NOT_FOUND);
    let mine = call(&x.router, Method::DELETE, &path, Some(&x.app_a), &[], None).await;
    assert_eq!(mine.status, StatusCode::NO_CONTENT);
    for gone in [
        path.clone(),
        format!("/v1/blobs/{out_id}"),
        format!("/v1/blobs/{input}"),
    ] {
        let r = call(&x.router, Method::GET, &gone, Some(&x.app_a), &[], None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{gone}");
    }
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM blobs")
        .fetch_one(&x.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);

    let open = create_job(&x, &x.app_a, "open", json!({})).await;
    let open = format!("/v1/jobs/{}", open.json()["id"].as_str().unwrap());
    let r = call(&x.router, Method::DELETE, &open, Some(&x.app_a), &[], None).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "not finished yet");
}

#[sqlx::test(migrations = "../../migrations")]
async fn bad_agent_results_are_rejected_and_retried(pool: PgPool) {
    let x = setup(pool).await;
    let n = &x.node;
    call(&x.router, Method::POST, "/v1/agent/register", Some(n), &[], Some(json!({"agent_version": "0.1.0", "os": "linux", "arch": "x86_64", "job_types": ["echo"]}))).await;
    for (i, result) in [json!("a string, not an object"), json!(42)]
        .into_iter()
        .enumerate()
    {
        let job = create_job(&x, &x.app_a, &format!("bad{i}"), json!({}))
            .await
            .json()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let claim = call(
            &x.router,
            Method::POST,
            "/v1/agent/claim",
            Some(n),
            &[],
            Some(json!({"job_types": ["echo"], "free_slots": 1, "wait_secs": 0})),
        )
        .await;
        let lease = claim.json()["jobs"][0]["lease_token"]
            .as_str()
            .unwrap()
            .to_owned();
        let r = call(
            &x.router,
            Method::POST,
            &format!("/v1/agent/jobs/{job}/complete"),
            Some(n),
            &[],
            Some(json!({"lease_token": lease, "result": result})),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(r.json()["code"], "invalid_result");
        let state = call(
            &x.router,
            Method::GET,
            &format!("/v1/jobs/{job}"),
            Some(&x.app_a),
            &[],
            None,
        )
        .await
        .json()["state"]
            .clone();
        assert_eq!(state, "RETRYING", "recorded as a failed attempt, not stuck");
        sqlx::query("UPDATE jobs SET state = 'CANCELED', finished_at = now() WHERE id = $1")
            .bind(job.parse::<Uuid>().unwrap())
            .execute(&x.pool)
            .await
            .unwrap();
    }
    // Unknown output blob.
    let job = create_job(&x, &x.app_a, "bad-blob", json!({})).await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let claim = call(
        &x.router,
        Method::POST,
        "/v1/agent/claim",
        Some(n),
        &[],
        Some(json!({"job_types": ["echo"], "free_slots": 1, "wait_secs": 0})),
    )
    .await;
    let lease = claim.json()["jobs"][0]["lease_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let r = call(
        &x.router,
        Method::POST,
        &format!("/v1/agent/jobs/{job}/complete"),
        Some(n),
        &[],
        Some(json!({"lease_token": lease, "result": {}, "output_blobs": [Uuid::new_v4()]})),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ------------------------------------------------------------------ admin

#[sqlx::test(migrations = "../../migrations")]
async fn admin_manages_apps_keys_and_nodes_with_audit(pool: PgPool) {
    let x = setup(pool).await;
    let a = &x.admin;
    let r = call(&x.router, Method::POST, "/v1/admin/apps", Some(a), &[], Some(json!({"name": "dossier", "sso_client_id": "dossier.access", "allowed_job_types": ["echo"]}))).await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{:?}",
        String::from_utf8_lossy(&r.body)
    );
    let app_id = r.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(
        call(
            &x.router,
            Method::POST,
            "/v1/admin/apps",
            Some(a),
            &[],
            Some(json!({"name": "dossier", "sso_client_id": "x"}))
        )
        .await
        .status,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &x.router,
            Method::POST,
            "/v1/admin/apps",
            Some(a),
            &[],
            Some(json!({"name": "bad", "sso_client_id": "y", "allowed_job_types": ["rm"]}))
        )
        .await
        .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(
            &x.router,
            Method::POST,
            "/v1/admin/apps",
            Some(a),
            &[],
            Some(json!({"name": "BAD NAME", "sso_client_id": "z"}))
        )
        .await
        .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // The new app's service token works at once, and stops when the app is disabled.
    let creds = Creds {
        bearer: Some(t::app_token("dossier.access")),
    };
    let list = || call(&x.router, Method::GET, "/v1/jobs", Some(&creds), &[], None);
    assert_eq!(list().await.status, StatusCode::OK);
    let patch = |v: Value| {
        let uri = format!("/v1/admin/apps/{app_id}");
        let r = &x.router;
        async move {
            call(r, Method::PATCH, &uri, Some(a), &[], Some(v))
                .await
                .status
        }
    };
    assert_eq!(patch(json!({"enabled": false})).await, StatusCode::OK);
    assert_eq!(list().await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(patch(json!({"enabled": true})).await, StatusCode::OK);

    // Webhook URL rules and secret.
    for bad in [
        "http://example.com/h",
        "https://user:pw@example.com/h",
        "https://example.com:8443/h",
        "ftp://example.com",
    ] {
        assert_eq!(
            call(
                &x.router,
                Method::PATCH,
                &format!("/v1/admin/apps/{app_id}"),
                Some(a),
                &[],
                Some(json!({"webhook_url": bad}))
            )
            .await
            .status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}"
        );
    }
    assert_eq!(
        call(
            &x.router,
            Method::PATCH,
            &format!("/v1/admin/apps/{app_id}"),
            Some(a),
            &[],
            Some(json!({"webhook_url": "https://dossier.example.com/hook", "unknown": 1}))
        )
        .await
        .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(
            &x.router,
            Method::PATCH,
            &format!("/v1/admin/apps/{app_id}"),
            Some(a),
            &[],
            Some(json!({"webhook_url": "https://dossier.example.com/hook"}))
        )
        .await
        .status,
        StatusCode::OK
    );
    let s = call(
        &x.router,
        Method::POST,
        &format!("/v1/admin/apps/{app_id}/webhook-secret"),
        Some(a),
        &[],
        None,
    )
    .await
    .json()["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(s.starts_with("whsec_"));
    let enc: Vec<u8> = sqlx::query_scalar("SELECT webhook_secret_enc FROM apps WHERE id = $1")
        .bind(app_id.parse::<Uuid>().unwrap())
        .fetch_one(&x.pool)
        .await
        .unwrap();
    assert!(
        !enc.windows(s.len()).any(|w| w == s.as_bytes()),
        "secret is encrypted at rest"
    );

    // Nodes: token works, rotation kills the old one, revoke kills the new one.
    let n = call(
        &x.router,
        Method::POST,
        "/v1/admin/nodes",
        Some(a),
        &[],
        Some(json!({"name": "node-2"})),
    )
    .await;
    assert_eq!(n.status, StatusCode::CREATED);
    let (node_id, tok) = (
        n.json()["node"]["id"].as_str().unwrap().to_owned(),
        n.json()["token"].as_str().unwrap().to_owned(),
    );
    let claim_body = json!({"job_types": [], "free_slots": 0, "wait_secs": 0});
    let nc = |tok: &str| Creds {
        bearer: Some(tok.to_owned()),
    };
    assert_eq!(
        call(
            &x.router,
            Method::POST,
            "/v1/agent/claim",
            Some(&nc(&tok)),
            &[],
            Some(claim_body.clone())
        )
        .await
        .status,
        StatusCode::OK
    );
    let tok2 = call(
        &x.router,
        Method::POST,
        &format!("/v1/admin/nodes/{node_id}/token"),
        Some(a),
        &[],
        None,
    )
    .await
    .json()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        call(
            &x.router,
            Method::POST,
            "/v1/agent/claim",
            Some(&nc(&tok)),
            &[],
            Some(claim_body.clone())
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED,
        "old token"
    );
    assert_eq!(
        call(
            &x.router,
            Method::POST,
            "/v1/agent/claim",
            Some(&nc(&tok2)),
            &[],
            Some(claim_body.clone())
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &x.router,
            Method::DELETE,
            &format!("/v1/admin/nodes/{node_id}"),
            Some(a),
            &[],
            None
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &x.router,
            Method::POST,
            "/v1/agent/claim",
            Some(&nc(&tok2)),
            &[],
            Some(claim_body)
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED,
        "revoked node"
    );
    let list = call(
        &x.router,
        Method::GET,
        "/v1/admin/nodes",
        Some(a),
        &[],
        None,
    )
    .await
    .json();
    assert!(
        list.to_string().find("token").is_none(),
        "listing never shows tokens"
    );

    // Job type limits: images must be digest-pinned.
    assert_eq!(
        call(
            &x.router,
            Method::PATCH,
            "/v1/admin/job-types/echo",
            Some(a),
            &[],
            Some(json!({"image": "alpine:latest"}))
        )
        .await
        .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let pinned = format!("hiver/echo@sha256:{}", "a".repeat(64));
    assert_eq!(
        call(
            &x.router,
            Method::PATCH,
            "/v1/admin/job-types/echo",
            Some(a),
            &[],
            Some(json!({"image": pinned, "timeout_secs": 30}))
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(
            &x.router,
            Method::PATCH,
            "/v1/admin/job-types/ghost",
            Some(a),
            &[],
            Some(json!({"enabled": false}))
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    // Every mutation is in the audit log; secrets are not.
    let audit = call(
        &x.router,
        Method::GET,
        "/v1/admin/audit?limit=100",
        Some(a),
        &[],
        None,
    )
    .await;
    let text = String::from_utf8_lossy(&audit.body).into_owned();
    for action in [
        "app.create",
        "app.update",
        "app.webhook_secret.rotate",
        "node.create",
        "node.token.rotate",
        "node.revoke",
        "job_type.update",
    ] {
        assert!(text.contains(action), "missing audit row {action}");
    }
    assert!(
        !text.contains(&s) && !text.contains(&tok),
        "no secrets in audit"
    );
    assert!(text.contains(ADMIN_EMAIL));
}

#[sqlx::test(migrations = "../../migrations")]
async fn admin_replays_dead_jobs(pool: PgPool) {
    let x = setup(pool).await;
    let job = create_job(&x, &x.app_a, "dead", json!({})).await.json()["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    sqlx::query("UPDATE jobs SET max_attempts = 1 WHERE id = $1")
        .bind(job)
        .execute(&x.pool)
        .await
        .unwrap();
    call(&x.router, Method::POST, "/v1/agent/register", Some(&x.node), &[], Some(json!({"agent_version": "0.1.0", "os": "linux", "arch": "x86_64", "job_types": ["echo"]}))).await;
    let claim = call(
        &x.router,
        Method::POST,
        "/v1/agent/claim",
        Some(&x.node),
        &[],
        Some(json!({"job_types": ["echo"], "free_slots": 1, "wait_secs": 0})),
    )
    .await;
    let lease = claim.json()["jobs"][0]["lease_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let f = call(&x.router, Method::POST, &format!("/v1/agent/jobs/{job}/fail"), Some(&x.node), &[], Some(json!({"lease_token": lease, "kind": "exit_code", "retryable": false, "message": "boom"}))).await;
    assert_eq!(
        f.status,
        StatusCode::OK,
        "{:?}",
        String::from_utf8_lossy(&f.body)
    );
    assert_eq!(f.json()["state"], "DEAD");
    let dlq = call(
        &x.router,
        Method::GET,
        "/v1/admin/dlq",
        Some(&x.admin),
        &[],
        None,
    )
    .await
    .json();
    assert_eq!(dlq[0]["job_id"], job.to_string());
    assert_eq!(
        call(
            &x.router,
            Method::POST,
            &format!("/v1/admin/dlq/{job}/replay"),
            Some(&x.admin),
            &[],
            None
        )
        .await
        .status,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            &format!("/v1/jobs/{job}"),
            Some(&x.app_a),
            &[],
            None
        )
        .await
        .json()["state"],
        "PENDING"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn installer_can_check_its_token_and_fetch_the_bundle(pool: PgPool) {
    let token = hiver_server::routes::admin::add_node_from_shell(&pool, "laptop-1")
        .await
        .unwrap();
    let file = std::env::temp_dir().join(format!("hiver-bundle-{}", Uuid::new_v4()));
    std::fs::write(&file, b"tarball").unwrap();
    let mut state = hiver_server::testing::state(pool).await;
    state.node_bundle = Some(file.clone());
    let r = hiver_server::app::router(state);
    let bearer = format!("Bearer {token}");
    let get = async |uri: &str, auth: &str| {
        let req = Request::builder()
            .uri(uri)
            .header("authorization", auth)
            .header("cf-connecting-ip", "203.0.113.9")
            .body(Body::empty())
            .unwrap();
        send(&r, req).await
    };

    let me = get("/v1/agent/me", &bearer).await;
    assert_eq!(me.json()["name"], "laptop-1");
    assert_eq!(me.json()["seen_secs_ago"], json!(null));
    assert_eq!(get("/v1/agent/bundle", &bearer).await.body, b"tarball");
    for uri in ["/v1/agent/me", "/v1/agent/bundle"] {
        assert_eq!(
            get(uri, "Bearer hvr_node_nope").await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
    }
    let script = get("/install.sh", "").await;
    let script = String::from_utf8(script.body).unwrap();
    assert!(
        script.contains("DEFAULT_URL=\"https://hiver.test\""),
        "{script}"
    );
    let _ = std::fs::remove_file(file);
}
