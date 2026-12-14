//! Schedules at the HTTP level: the server's claim gate, admin routes, heartbeat payload.

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use hiver_core::keys::{self, KeyKind};
use hiver_server::{
    app,
    queue::{NewJob, create_job},
    testing as t,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN: &str = "admin@example.com";

struct Ctx {
    pool: PgPool,
    router: Router,
    node_id: Uuid,
    app_id: Uuid,
    node_jwt: String,
    node_key: String,
}

async fn setup(pool: PgPool) -> Ctx {
    let state = t::state(pool.clone()).await;
    let app_id: Uuid = sqlx::query_scalar("INSERT INTO apps (name, access_client_id, allowed_job_types) VALUES ('app-a','app-a.access','{echo}') RETURNING id").fetch_one(&pool).await.unwrap();
    let nk = keys::generate(KeyKind::Node);
    let node_id: Uuid = sqlx::query_scalar("INSERT INTO nodes (name, access_client_id, token_prefix, token_hash) VALUES ('node-1','node-1.access',$1,$2) RETURNING id").bind(&nk.prefix).bind(&nk.hash).fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO admin_users (email) VALUES ($1)")
        .bind(ADMIN)
        .execute(&pool)
        .await
        .unwrap();
    let c = Ctx {
        router: app::router(state),
        pool,
        node_id,
        app_id,
        node_jwt: t::service_jwt(t::AUD_AGENT, "node-1.access"),
        node_key: nk.display,
    };
    let (s, _) = node(&c, "/v1/agent/register", json!({"agent_version":"t","os":"linux","arch":"x86_64","cpu_cores":2,"job_types":["echo"]})).await;
    assert_eq!(s, StatusCode::OK);
    c
}

async fn call(
    c: &Ctx,
    m: Method,
    uri: &str,
    headers: &[(&str, String)],
    body: Value,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(m)
        .uri(uri)
        .header("content-type", "application/json");
    for (k, v) in headers {
        b = b.header(*k, v);
    }
    let r = c
        .router
        .clone()
        .oneshot(b.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let s = r.status();
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    (s, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn node(c: &Ctx, uri: &str, body: Value) -> (StatusCode, Value) {
    call(
        c,
        Method::POST,
        uri,
        &[
            ("cf-access-jwt-assertion", c.node_jwt.clone()),
            ("authorization", format!("Bearer {}", c.node_key)),
        ],
        body,
    )
    .await
}

async fn admin(c: &Ctx, m: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    call(
        c,
        m,
        uri,
        &[("cf-access-jwt-assertion", t::user_jwt(t::AUD_ADMIN, ADMIN))],
        body,
    )
    .await
}

async fn claim(c: &Ctx) -> (StatusCode, Value) {
    node(
        c,
        "/v1/agent/claim",
        json!({"free_slots":1,"job_types":["echo"],"wait_secs":0}),
    )
    .await
}

async fn queue_job(c: &Ctx, key: &str) {
    create_job(
        &c.pool,
        NewJob {
            app_id: c.app_id,
            job_type: "echo".into(),
            params: json!({}),
            idempotency_key: key.into(),
            request_hash: key.as_bytes().to_vec(),
            priority: 5,
            inputs: vec![],
        },
    )
    .await
    .unwrap();
}

/// A one-hour window on a weekday that is not today (UTC): closed right now.
fn closed_now() -> Value {
    let today = i64::from(
        time::OffsetDateTime::now_utc()
            .weekday()
            .number_days_from_monday(),
    );
    json!({"tz":"UTC","windows":[{"weekday":(today + 3) % 7,"start_min":0,"end_min":60}]})
}

fn all_week_utc() -> Value {
    json!({"tz":"UTC","windows": (0..7).map(|d| json!({"weekday":d,"start_min":0,"end_min":1440})).collect::<Vec<_>>()})
}

#[sqlx::test(migrations = "../../migrations")]
async fn claim_is_204_when_the_gate_is_closed_even_with_a_full_queue(pool: PgPool) {
    let c = setup(pool).await;
    for i in 0..5 {
        queue_job(&c, &format!("j{i}")).await;
    }
    let id = c.node_id;
    // Auto, no windows: no restriction. Add a window that is not open now: closed.
    admin(
        &c,
        Method::PUT,
        &format!("/v1/admin/nodes/{id}/schedule"),
        closed_now(),
    )
    .await;
    assert_eq!(claim(&c).await.0, StatusCode::NO_CONTENT);
    // Paused beats everything.
    admin(
        &c,
        Method::PUT,
        &format!("/v1/admin/nodes/{id}/schedule"),
        all_week_utc(),
    )
    .await;
    admin(
        &c,
        Method::POST,
        &format!("/v1/admin/nodes/{id}/mode"),
        json!({"mode":"paused"}),
    )
    .await;
    assert_eq!(
        claim(&c).await.0,
        StatusCode::NO_CONTENT,
        "paused inside an open window"
    );
    // Back to auto inside an all-week window: open.
    admin(
        &c,
        Method::POST,
        &format!("/v1/admin/nodes/{id}/mode"),
        json!({"mode":"auto"}),
    )
    .await;
    let (s, v) = claim(&c).await;
    assert_eq!(
        (s, v["jobs"].as_array().map(Vec::len)),
        (StatusCode::OK, Some(1))
    );
    // Drain closes it again, forced or not.
    admin(
        &c,
        Method::POST,
        &format!("/v1/admin/nodes/{id}/mode"),
        json!({"mode":"forced"}),
    )
    .await;
    admin(
        &c,
        Method::POST,
        &format!("/v1/admin/nodes/{id}/drain"),
        json!({"draining":true}),
    )
    .await;
    assert_eq!(claim(&c).await.0, StatusCode::NO_CONTENT);
    admin(
        &c,
        Method::POST,
        &format!("/v1/admin/nodes/{id}/drain"),
        json!({"draining":false}),
    )
    .await;
    assert_eq!(claim(&c).await.0, StatusCode::OK);
    // Nothing was handed out while closed.
    let (running,): (i64,) = sqlx::query_as("SELECT count(*) FROM jobs WHERE state = 'RUNNING'")
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(running, 2);
}

#[sqlx::test(migrations = "../../migrations")]
async fn forced_with_a_deadline_expires_back_to_the_windows(pool: PgPool) {
    let c = setup(pool).await;
    queue_job(&c, "j").await;
    let id = c.node_id;
    let soon = time::OffsetDateTime::now_utc().unix_timestamp() + 3600;
    let (s, v) = admin(
        &c,
        Method::POST,
        &format!("/v1/admin/nodes/{id}/mode"),
        json!({"mode":"forced","until":soon}),
    )
    .await;
    assert_eq!(
        (s, v["state"]["state"].as_str()),
        (StatusCode::OK, Some("forced"))
    );
    // Let the deadline pass in the database.
    admin(
        &c,
        Method::PUT,
        &format!("/v1/admin/nodes/{id}/schedule"),
        closed_now(),
    )
    .await;
    sqlx::query("UPDATE nodes SET mode_until = now() - interval '1 second' WHERE id = $1")
        .bind(id)
        .execute(&c.pool)
        .await
        .unwrap();
    assert_eq!(
        claim(&c).await.0,
        StatusCode::NO_CONTENT,
        "expired force falls back to the closed window"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn admin_input_is_validated_and_audited(pool: PgPool) {
    let c = setup(pool).await;
    let u = format!("/v1/admin/nodes/{}/schedule", c.node_id);
    let bad = [
        json!({"tz":"Mars/Olympus","windows":[]}),
        json!({"tz":"UTC","windows":[{"weekday":7,"start_min":0,"end_min":60}]}),
        json!({"tz":"UTC","windows":[{"weekday":0,"start_min":600,"end_min":600}]}),
        json!({"tz":"UTC","windows":[{"weekday":0,"start_min":0,"end_min":1441}]}),
        json!({"tz":"UTC","windows":[],"extra":1}),
    ];
    for b in bad {
        assert_eq!(
            admin(&c, Method::PUT, &u, b.clone()).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{b}"
        );
    }
    let (s, v) = admin(&c, Method::PUT, &u, json!({"tz":"Europe/Vienna","windows":[{"weekday":0,"start_min":1320,"end_min":1440},{"weekday":1,"start_min":0,"end_min":120}]})).await;
    assert_eq!(
        (s, v["spec"]["tz"].as_str()),
        (StatusCode::OK, Some("Europe/Vienna"))
    );
    let past = time::OffsetDateTime::now_utc().unix_timestamp() - 10;
    let m = format!("/v1/admin/nodes/{}/mode", c.node_id);
    assert_eq!(
        admin(&c, Method::POST, &m, json!({"mode":"paused","until":past}))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        admin(
            &c,
            Method::POST,
            &m,
            json!({"mode":"auto","until":past + 99999})
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (n,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM audit_log WHERE action = 'node.schedule'")
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(n, 1, "only the accepted change is audited");
    // An app (wrong role) cannot touch schedules.
    let (s, _) = call(
        &c,
        Method::PUT,
        &u,
        &[(
            "cf-access-jwt-assertion",
            t::service_jwt(t::AUD_API, "app-a.access"),
        )],
        all_week_utc(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_new_node_with_no_schedule_is_not_locked_out(pool: PgPool) {
    let c = setup(pool).await;
    queue_job(&c, "j").await;
    assert_eq!(claim(&c).await.0, StatusCode::OK);
}

#[sqlx::test(migrations = "../../migrations")]
async fn heartbeat_carries_the_schedule_and_records_off_hours(pool: PgPool) {
    let c = setup(pool).await;
    admin(
        &c,
        Method::PUT,
        &format!("/v1/admin/nodes/{}/schedule", c.node_id),
        all_week_utc(),
    )
    .await;
    let (s, v) = node(
        &c,
        "/v1/agent/heartbeat",
        json!({"active_jobs":[],"off_hours":true}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["schedule"]["tz"], "UTC");
    assert_eq!(v["schedule"]["windows"].as_array().unwrap().len(), 7);
    assert_eq!(v["schedule_state"], "open");
    let (off,): (bool,) = sqlx::query_as("SELECT off_hours FROM nodes WHERE id = $1")
        .bind(c.node_id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert!(off);
}
