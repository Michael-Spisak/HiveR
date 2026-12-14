//! Shared fixtures for the server integration tests.
#![allow(dead_code)]

use hiver_core::job::FailKind;
use hiver_server::queue::{ClaimRequest, Created, FailReport, NewJob, create_job};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

// ---------------------------------------------------------------- fixtures

pub async fn app(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO apps (name, access_client_id) VALUES ($1, $1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

pub async fn node(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO nodes (name, access_client_id, token_prefix, token_hash) \
         VALUES ($1, $1, $1, '\\x00') RETURNING id",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

pub async fn job_type(pool: &PgPool, name: &str, max_conc: Option<i32>, max_attempts: i32) {
    sqlx::query(
        "INSERT INTO job_types (name, timeout_secs, mem_mb, cpu_millis, max_concurrency, max_attempts) \
         VALUES ($1, 60, 128, 500, $2, $3)",
    )
    .bind(name)
    .bind(max_conc)
    .bind(max_attempts)
    .execute(pool)
    .await
    .unwrap();
}

pub fn new_job(app_id: Uuid, ty: &str, key: &str) -> NewJob {
    NewJob {
        app_id,
        job_type: ty.into(),
        params: json!({"k": key}),
        idempotency_key: key.into(),
        request_hash: key.as_bytes().to_vec(),
        priority: 5,
        inputs: vec![],
    }
}

pub fn claim_req(node_id: Uuid, ty: &str, slots: i32) -> ClaimRequest {
    ClaimRequest {
        node_id,
        job_types: vec![ty.into()],
        free_slots: slots,
        lease_secs: 60,
    }
}

pub async fn make(pool: &PgPool, app_id: Uuid, ty: &str, key: &str) -> Uuid {
    match create_job(pool, new_job(app_id, ty, key)).await.unwrap() {
        Created::New(j) => j.id,
        Created::Existing(_) => panic!("unexpected existing"),
    }
}

pub async fn state_of(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT state FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

pub fn fail_report(kind: FailKind, retryable: bool) -> FailReport {
    FailReport {
        kind,
        retryable,
        exit_code: Some(1),
        message: "boom".into(),
    }
}
