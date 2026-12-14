//! HTTP-level tests: authentication, role separation, tenant isolation, input limits, flows.
//! A fake Cloudflare Access key signs the JWTs. Requests go through the real router.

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

const ADMIN_EMAIL: &str = "admin@example.com";

#[derive(Clone)]
struct Creds {
    jwt: String,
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
    let id: Uuid = sqlx::query_scalar("INSERT INTO apps (name, access_client_id, allowed_job_types) VALUES ($1, $2, '{echo}') RETURNING id")
        .bind(name)
        .bind(format!("{name}.access"))
        .fetch_one(pool)
        .await
        .unwrap();
    let k = keys::generate(KeyKind::App);
    sqlx::query("INSERT INTO app_keys (app_id, prefix, key_hash) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(&k.prefix)
        .bind(&k.hash)
        .execute(pool)
        .await
        .unwrap();
    (
        id,
        Creds {
            jwt: t::service_jwt(t::AUD_API, &format!("{name}.access")),
            bearer: Some(k.display),
        },
    )
}

async fn setup(pool: PgPool) -> Ctx {
    let state = t::state(pool.clone()).await;
    let (app_a_id, app_a) = make_app(&pool, "app-a").await;
    let (_, app_b) = make_app(&pool, "app-b").await;
    let nk = keys::generate(KeyKind::Node);
    let node_id: Uuid = sqlx::query_scalar("INSERT INTO nodes (name, access_client_id, token_prefix, token_hash) VALUES ('node-1', 'node-1.access', $1, $2) RETURNING id")
        .bind(&nk.prefix)
        .bind(&nk.hash)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO admin_users (email) VALUES ($1)")
        .bind(ADMIN_EMAIL)
        .execute(&pool)
        .await
        .unwrap();
    Ctx {
        router: app::router(state),
        pool,
        app_a,
        app_b,
        node: Creds {
            jwt: t::service_jwt(t::AUD_AGENT, "node-1.access"),
            bearer: Some(nk.display),
        },
        admin: Creds {
            jwt: t::user_jwt(t::AUD_ADMIN, ADMIN_EMAIL),
            bearer: None,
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
    if let Some(c) = c {
        b = b.header("cf-access-jwt-assertion", &c.jwt);
        if let Some(k) = &c.bearer {
            b = b.header("authorization", format!("Bearer {k}"));
        }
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
        (Method::POST, format!("/v1/admin/apps/{id}/keys"), "admin"),
        (
            Method::DELETE,
            format!("/v1/admin/apps/{id}/keys/{id}"),
            "admin",
        ),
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
    for (m, path, owner) in &routes {
        let anon = call(&x.router, m.clone(), path, None, &[], None).await;
        assert_eq!(
            anon.status,
            StatusCode::UNAUTHORIZED,
            "{m} {path} without credentials"
        );
        for (role, creds) in roles {
            let r = call(
                &x.router,
                m.clone(),
                path,
                Some(creds),
                &[("x-lease-token", &id.to_string())],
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
                assert_eq!(
                    r.status,
                    StatusCode::UNAUTHORIZED,
                    "{m} {path} must reject {role}"
                );
                assert_eq!(r.json()["code"], "unauthorized");
            }
        }
    }
}

// ------------------------------------------------------------------ 401 cases

#[sqlx::test(migrations = "../../migrations")]
async fn bad_tokens_all_give_401(pool: PgPool) {
    let x = setup(pool).await;
    let key = x.app_a.bearer.clone().unwrap();
    let with = |jwt: String| Creds {
        jwt,
        bearer: Some(key.clone()),
    };

    let mut expired = t::claims(t::AUD_API);
    expired["exp"] = json!(1_000_000);
    expired["common_name"] = json!("app-a.access");
    let mut wrong_iss = t::claims(t::AUD_API);
    wrong_iss["iss"] = json!("https://evil.cloudflareaccess.com");
    wrong_iss["common_name"] = json!("app-a.access");
    let mut no_exp = t::claims(t::AUD_API);
    no_exp.as_object_mut().unwrap().remove("exp");
    no_exp["common_name"] = json!("app-a.access");
    let mut forged = t::claims(t::AUD_API);
    forged["common_name"] = json!("app-a.access");

    let cases: Vec<(&str, Creds)> = vec![
        ("garbage jwt", with("not.a.jwt".into())),
        ("empty jwt", with(String::new())),
        ("expired", with(t::sign_claims(&expired, false))),
        ("wrong issuer", with(t::sign_claims(&wrong_iss, false))),
        ("no exp", with(t::sign_claims(&no_exp, false))),
        ("forged signature", with(t::sign_claims(&forged, true))),
        (
            "wrong aud (agent)",
            with(t::service_jwt(t::AUD_AGENT, "app-a.access")),
        ),
        (
            "wrong aud (admin)",
            with(t::service_jwt(t::AUD_ADMIN, "app-a.access")),
        ),
        (
            "user token on app route",
            with(t::user_jwt(t::AUD_API, ADMIN_EMAIL)),
        ),
        (
            "client id of another app",
            with(t::service_jwt(t::AUD_API, "app-b.access")),
        ),
        (
            "unknown client id",
            with(t::service_jwt(t::AUD_API, "nobody")),
        ),
        (
            "valid jwt, key of another app",
            Creds {
                jwt: x.app_a.jwt.clone(),
                bearer: x.app_b.bearer.clone(),
            },
        ),
        (
            "valid jwt, no key",
            Creds {
                jwt: x.app_a.jwt.clone(),
                bearer: None,
            },
        ),
        (
            "valid jwt, malformed key",
            Creds {
                jwt: x.app_a.jwt.clone(),
                bearer: Some("hvr_app_xx_yy".into()),
            },
        ),
        (
            "valid jwt, node token as key",
            Creds {
                jwt: x.app_a.jwt.clone(),
                bearer: x.node.bearer.clone(),
            },
        ),
    ];
    for (name, c) in cases {
        let r = call(&x.router, Method::GET, "/v1/jobs", Some(&c), &[], None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{name}");
        assert_eq!(
            r.json()["code"],
            "unauthorized",
            "{name}: same body for every failure"
        );
    }
    // Key without a JWT at all.
    let r = call(
        &x.router,
        Method::GET,
        "/v1/jobs",
        Some(&Creds {
            jwt: String::new(),
            bearer: Some(key),
        }),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // Admin not on the allow-list.
    let stranger = Creds {
        jwt: t::user_jwt(t::AUD_ADMIN, "stranger@example.com"),
        bearer: None,
    };
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            "/v1/admin/apps",
            Some(&stranger),
            &[],
            None
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED
    );
    // Service token on admin route.
    let svc = Creds {
        jwt: t::service_jwt(t::AUD_ADMIN, "app-a.access"),
        bearer: None,
    };
    assert_eq!(
        call(
            &x.router,
            Method::GET,
            "/v1/admin/apps",
            Some(&svc),
            &[],
            None
        )
        .await
        .status,
        StatusCode::UNAUTHORIZED
    );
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
    sqlx::query("UPDATE app_keys SET revoked_at = now() WHERE app_id = $1")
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
        "revoked key"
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
            &[("x-lease-token", &lease)],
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
    let r = call(&x.router, Method::POST, "/v1/admin/apps", Some(a), &[], Some(json!({"name": "dossier", "access_client_id": "dossier.access", "allowed_job_types": ["echo"]}))).await;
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
            Some(json!({"name": "dossier", "access_client_id": "x"}))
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
            Some(json!({"name": "bad", "access_client_id": "y", "allowed_job_types": ["rm"]}))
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
            Some(json!({"name": "BAD NAME", "access_client_id": "z"}))
        )
        .await
        .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // New key works at once; the plain key is shown once and only its hash is stored.
    let k = call(
        &x.router,
        Method::POST,
        &format!("/v1/admin/apps/{app_id}/keys"),
        Some(a),
        &[],
        None,
    )
    .await;
    assert_eq!(k.status, StatusCode::CREATED);
    let (key, key_id) = (
        k.json()["key"].as_str().unwrap().to_owned(),
        k.json()["key_id"].as_str().unwrap().to_owned(),
    );
    let creds = Creds {
        jwt: t::service_jwt(t::AUD_API, "dossier.access"),
        bearer: Some(key.clone()),
    };
    assert_eq!(
        call(&x.router, Method::GET, "/v1/jobs", Some(&creds), &[], None)
            .await
            .status,
        StatusCode::OK
    );
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM app_keys WHERE key_hash = $1 AND prefix = $2")
            .bind(keys::parse(KeyKind::App, &key).unwrap().hash)
            .bind(keys::parse(KeyKind::App, &key).unwrap().prefix)
            .fetch_one(&x.pool)
            .await
            .unwrap();
    assert_eq!(stored, 1);
    assert_eq!(
        call(
            &x.router,
            Method::DELETE,
            &format!("/v1/admin/apps/{app_id}/keys/{key_id}"),
            Some(a),
            &[],
            None
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&x.router, Method::GET, "/v1/jobs", Some(&creds), &[], None)
            .await
            .status,
        StatusCode::UNAUTHORIZED,
        "revoked key fails on the next request"
    );
    assert_eq!(
        call(
            &x.router,
            Method::DELETE,
            &format!("/v1/admin/apps/{app_id}/keys/{key_id}"),
            Some(a),
            &[],
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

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
        Some(json!({"name": "node-2", "access_client_id": "node-2.access"})),
    )
    .await;
    assert_eq!(n.status, StatusCode::CREATED);
    let (node_id, tok) = (
        n.json()["node"]["id"].as_str().unwrap().to_owned(),
        n.json()["token"].as_str().unwrap().to_owned(),
    );
    let claim_body = json!({"job_types": [], "free_slots": 0, "wait_secs": 0});
    let nc = |tok: &str| Creds {
        jwt: t::service_jwt(t::AUD_AGENT, "node-2.access"),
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
        "app.key.create",
        "app.key.revoke",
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
        !text.contains(&key) && !text.contains(&s) && !text.contains(&tok),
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
