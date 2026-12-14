//! Read-only queries for the dashboard. Static SQL. Ages are seconds by the database clock.

use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(sqlx::FromRow, Serialize)]
pub struct NodeRow {
    pub id: Uuid,
    pub name: String,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub agent_version: Option<String>,
    pub active_jobs: i32,
    pub cpu_pct: Option<f32>,
    pub ram_total_mb: Option<i32>,
    pub ram_free_mb: Option<i32>,
    pub disk_free_mb: Option<i64>,
    pub vram_total_mb: Option<i32>,
    pub draining: bool,
    pub enabled: bool,
    pub online: bool,
    pub seen_secs_ago: Option<i64>,
}

pub async fn nodes(pool: &PgPool) -> Result<Vec<NodeRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, name, os, arch, agent_version, active_jobs, cpu_pct, ram_total_mb, ram_free_mb, disk_free_mb, vram_total_mb, draining, enabled, \
                COALESCE(last_seen_at > now() - interval '45 seconds', false) AS online, \
                EXTRACT(EPOCH FROM now() - last_seen_at)::bigint AS seen_secs_ago \
         FROM nodes WHERE revoked_at IS NULL ORDER BY name",
    )
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow, Serialize)]
pub struct RunningRow {
    pub id: Uuid,
    pub job_type: String,
    pub attempt: i32,
    pub max_attempts: i32,
    pub node: Option<String>,
    pub running_secs: Option<i64>,
}

pub async fn running(pool: &PgPool) -> Result<Vec<RunningRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT j.id, j.job_type, j.attempt, j.max_attempts, n.name AS node, \
                EXTRACT(EPOCH FROM now() - j.started_at)::bigint AS running_secs \
         FROM jobs j LEFT JOIN nodes n ON n.id = j.node_id WHERE j.state = 'RUNNING' \
         ORDER BY j.started_at LIMIT 100",
    )
    .fetch_all(pool)
    .await
}

#[derive(Default, Serialize)]
pub struct Totals {
    pub pending: i64,
    pub running: i64,
    pub retrying: i64,
    pub done: i64,
    pub dead: i64,
    pub canceled: i64,
    pub today_created: i64,
    pub today_done: i64,
    pub today_failed: i64,
    pub today_dead: i64,
}

pub async fn totals(pool: &PgPool) -> Result<Totals, sqlx::Error> {
    let by_state: Vec<(String, i64)> =
        sqlx::query_as("SELECT state, count(*) FROM jobs GROUP BY state")
            .fetch_all(pool)
            .await?;
    let (c, d, f, x): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(sum(created),0)::bigint, COALESCE(sum(done),0)::bigint, COALESCE(sum(failed),0)::bigint, COALESCE(sum(dead),0)::bigint \
         FROM job_counters WHERE day = current_date",
    )
    .fetch_one(pool)
    .await?;
    let mut t = Totals {
        today_created: c,
        today_done: d,
        today_failed: f,
        today_dead: x,
        ..Totals::default()
    };
    for (state, n) in by_state {
        match state.as_str() {
            "PENDING" => t.pending = n,
            "RUNNING" => t.running = n,
            "RETRYING" => t.retrying = n,
            "DONE" => t.done = n,
            "DEAD" => t.dead = n,
            "CANCELED" => t.canceled = n,
            _ => {}
        }
    }
    Ok(t)
}

#[derive(sqlx::FromRow, Serialize)]
pub struct QueueRow {
    pub job_type: String,
    pub pending: i64,
    pub running: i64,
    pub retrying: i64,
}

pub async fn queues(pool: &PgPool) -> Result<Vec<QueueRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT job_type, count(*) FILTER (WHERE state = 'PENDING') AS pending, \
                count(*) FILTER (WHERE state = 'RUNNING') AS running, \
                count(*) FILTER (WHERE state = 'RETRYING') AS retrying \
         FROM jobs WHERE state IN ('PENDING','RUNNING','RETRYING') GROUP BY job_type ORDER BY job_type",
    )
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow, Serialize)]
pub struct JobRow {
    pub id: Uuid,
    pub app: String,
    pub job_type: String,
    pub state: String,
    pub attempt: i32,
    pub max_attempts: i32,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub age_secs: i64,
}

pub const STATES: [&str; 6] = ["PENDING", "RUNNING", "RETRYING", "DONE", "DEAD", "CANCELED"];

pub async fn jobs(pool: &PgPool, state: Option<&str>) -> Result<Vec<JobRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT j.id, a.name AS app, j.job_type, j.state, j.attempt, j.max_attempts, j.error_code, \
                left(j.error_message, 300) AS error_message, \
                EXTRACT(EPOCH FROM now() - j.created_at)::bigint AS age_secs \
         FROM jobs j JOIN apps a ON a.id = j.app_id WHERE ($1::text IS NULL OR j.state = $1) \
         ORDER BY j.created_at DESC, j.id DESC LIMIT 50",
    )
    .bind(state)
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow, Serialize)]
pub struct DeadRow {
    pub job_id: Uuid,
    pub app: String,
    pub job_type: String,
    pub attempt: i32,
    pub last_error: String,
    pub age_secs: i64,
}

pub async fn dead(pool: &PgPool) -> Result<Vec<DeadRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT d.job_id, a.name AS app, j.job_type, j.attempt, left(d.last_error, 300) AS last_error, \
                EXTRACT(EPOCH FROM now() - d.died_at)::bigint AS age_secs \
         FROM dead_letters d JOIN jobs j ON j.id = d.job_id JOIN apps a ON a.id = j.app_id \
         WHERE j.state = 'DEAD' AND d.discarded_at IS NULL ORDER BY d.died_at DESC LIMIT 100",
    )
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow, Serialize)]
pub struct Health {
    /// Seconds the oldest expired lease has waited for the reaper. 0 when none.
    pub reaper_lag: i64,
    pub webhook_pending: i64,
    pub webhook_failed: i64,
    pub oldest_pending: i64,
}

pub async fn health(pool: &PgPool) -> Result<Health, sqlx::Error> {
    sqlx::query_as(
        "SELECT COALESCE((SELECT EXTRACT(EPOCH FROM now() - min(lease_expires_at))::bigint FROM jobs \
                          WHERE state = 'RUNNING' AND lease_expires_at < now()), 0) AS reaper_lag, \
                (SELECT count(*) FROM webhook_outbox WHERE state = 'pending') AS webhook_pending, \
                (SELECT count(*) FROM webhook_outbox WHERE state = 'failed') AS webhook_failed, \
                COALESCE((SELECT EXTRACT(EPOCH FROM now() - min(run_at))::bigint FROM jobs \
                          WHERE state IN ('PENDING','RETRYING') AND run_at <= now()), 0) AS oldest_pending",
    )
    .fetch_one(pool)
    .await
}
