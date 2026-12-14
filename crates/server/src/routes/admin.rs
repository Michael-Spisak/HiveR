//! Routes for role `admin`. Every mutation writes an audit row in the same transaction.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get, patch, post},
};
use hiver_core::{
    api::{
        admin::{
            AppView, AuditView, CreateApp, CreateNode, KeyCreated, NodeCreated, NodeView, PatchApp,
            PatchJobType, SecretCreated,
        },
        app::JobList,
    },
    job::types::registry,
    keys::{self, KeyKind},
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::fmt_ts;
use crate::{
    app::AppState,
    audit::{self, ActorType, Entry},
    auth::AdminAuth,
    error::ApiError,
    extract::ApiJson,
    queue::{self, QueueError},
    ssrf,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/apps", post(create_app).get(list_apps))
        .route("/apps/{id}", patch(patch_app))
        .route("/apps/{id}/keys", post(create_key))
        .route("/apps/{id}/keys/{key}", delete(revoke_key))
        .route("/apps/{id}/webhook-secret", post(rotate_webhook_secret))
        .route("/nodes", post(create_node).get(list_nodes))
        .route("/nodes/{id}/token", post(rotate_node_token))
        .route("/nodes/{id}", delete(revoke_node))
        .route("/jobs", get(list_jobs))
        .route("/dlq", get(list_dlq))
        .route("/dlq/{id}/replay", post(replay))
        .route("/dlq/{id}", delete(discard))
        .route("/job-types/{name}", patch(patch_job_type))
        .route("/audit", get(list_audit))
        .merge(super::admin_ai::routes())
        .merge(super::admin_sched::routes())
        .merge(super::admin_os::routes())
}

pub(super) fn db(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::new(StatusCode::CONFLICT, "conflict", "already exists")
        }
        sqlx::Error::Database(d) if d.is_check_violation() => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_input",
            "value out of range",
        ),
        _ => QueueError::from(e).into(),
    }
}

pub(super) async fn audit_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    admin: &str,
    action: &str,
    target: (&str, &str),
    details: serde_json::Value,
) -> Result<(), ApiError> {
    audit::record(
        tx,
        Entry {
            actor: ActorType::Admin,
            actor_id: admin,
            action,
            target: Some(target),
            details,
        },
    )
    .await
    .map_err(db)
}

#[derive(sqlx::FromRow)]
struct AppRow {
    id: Uuid,
    name: String,
    access_client_id: String,
    allowed_job_types: Vec<String>,
    webhook_url: Option<String>,
    max_queued: i32,
    max_jobs_per_day: i32,
    max_attempts_cap: i32,
    rate_per_sec: i32,
    enabled: bool,
    ai_enabled: bool,
}

macro_rules! app_cols {
    () => {
        "id, name, access_client_id, allowed_job_types, webhook_url, max_queued, max_jobs_per_day, max_attempts_cap, rate_per_sec, enabled, ai_enabled"
    };
}

impl From<AppRow> for AppView {
    fn from(r: AppRow) -> Self {
        Self {
            id: r.id,
            name: r.name,
            access_client_id: r.access_client_id,
            allowed_job_types: r.allowed_job_types,
            webhook_url: r.webhook_url,
            max_queued: r.max_queued,
            max_jobs_per_day: r.max_jobs_per_day,
            max_attempts_cap: r.max_attempts_cap,
            rate_per_sec: r.rate_per_sec,
            enabled: r.enabled,
            ai_enabled: r.ai_enabled,
        }
    }
}

fn check_types(types: &[String]) -> Result<(), ApiError> {
    match types.iter().find(|t| registry().get(t).is_none()) {
        Some(_) => Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown_job_type",
            "unknown job type",
        )),
        None => Ok(()),
    }
}

fn check_client_id(s: &str) -> Result<(), ApiError> {
    if s.is_empty() || s.len() > 128 || !s.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ApiError::bad_request("invalid access_client_id"));
    }
    Ok(())
}

async fn create_app(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    ApiJson(r): ApiJson<CreateApp>,
) -> Result<(StatusCode, Json<AppView>), ApiError> {
    check_types(&r.allowed_job_types)?;
    check_client_id(&r.access_client_id)?;
    let mut tx = st.pool.begin().await.map_err(db)?;
    let row: AppRow = sqlx::query_as(concat!(
        "INSERT INTO apps (name, access_client_id, allowed_job_types) VALUES ($1, $2, $3) RETURNING ",
        app_cols!()
    ))
    .bind(&r.name)
    .bind(&r.access_client_id)
    .bind(&r.allowed_job_types)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    audit_tx(
        &mut tx,
        &a.email,
        "app.create",
        ("app", &row.id.to_string()),
        json!({ "name": row.name }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok((StatusCode::CREATED, Json(row.into())))
}

async fn list_apps(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<AppView>>, ApiError> {
    let rows: Vec<AppRow> =
        sqlx::query_as(concat!("SELECT ", app_cols!(), " FROM apps ORDER BY name"))
            .fetch_all(&st.pool)
            .await
            .map_err(db)?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

async fn patch_app(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
    ApiJson(p): ApiJson<PatchApp>,
) -> Result<Json<AppView>, ApiError> {
    if let Some(t) = &p.allowed_job_types {
        check_types(t)?;
    }
    if let Some(u) = &p.webhook_url {
        ssrf::parse_url(u).map_err(|e| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_webhook_url",
                e.to_string(),
            )
        })?;
    }
    let mut tx = st.pool.begin().await.map_err(db)?;
    let row: Option<AppRow> = sqlx::query_as(concat!(
        "UPDATE apps SET allowed_job_types = COALESCE($2, allowed_job_types), webhook_url = COALESCE($3, webhook_url), \
           max_queued = COALESCE($4, max_queued), max_jobs_per_day = COALESCE($5, max_jobs_per_day), \
           max_attempts_cap = COALESCE($6, max_attempts_cap), rate_per_sec = COALESCE($7, rate_per_sec), \
           enabled = COALESCE($8, enabled), ai_enabled = COALESCE($9, ai_enabled), updated_at = now() WHERE id = $1 RETURNING ",
        app_cols!()
    ))
    .bind(id)
    .bind(&p.allowed_job_types)
    .bind(&p.webhook_url)
    .bind(p.max_queued)
    .bind(p.max_jobs_per_day)
    .bind(p.max_attempts_cap)
    .bind(p.rate_per_sec)
    .bind(p.enabled)
    .bind(p.ai_enabled)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let row = row.ok_or_else(ApiError::not_found)?;
    audit_tx(
        &mut tx,
        &a.email,
        "app.update",
        ("app", &id.to_string()),
        json!(p),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(row.into()))
}

async fn create_key(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(app): Path<Uuid>,
) -> Result<(StatusCode, Json<KeyCreated>), ApiError> {
    let k = keys::generate(KeyKind::App);
    let mut tx = st.pool.begin().await.map_err(db)?;
    let id: Option<(Uuid,)> = sqlx::query_as(
        "INSERT INTO app_keys (app_id, prefix, key_hash) SELECT id, $2, $3 FROM apps WHERE id = $1 RETURNING id",
    )
    .bind(app)
    .bind(&k.prefix)
    .bind(&k.hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let (key_id,) = id.ok_or_else(ApiError::not_found)?;
    audit_tx(
        &mut tx,
        &a.email,
        "app.key.create",
        ("app", &app.to_string()),
        json!({ "key_id": key_id, "prefix": k.prefix }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok((
        StatusCode::CREATED,
        Json(KeyCreated {
            key_id,
            key: k.display,
        }),
    ))
}

async fn revoke_key(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path((app, key)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query("UPDATE app_keys SET revoked_at = now() WHERE id = $1 AND app_id = $2 AND revoked_at IS NULL")
        .bind(key)
        .bind(app)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found());
    }
    audit_tx(
        &mut tx,
        &a.email,
        "app.key.revoke",
        ("app", &app.to_string()),
        json!({ "key_id": key }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rotate_webhook_secret(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(app): Path<Uuid>,
) -> Result<Json<SecretCreated>, ApiError> {
    let mut raw = [0u8; 32];
    rand::fill(&mut raw);
    let secret = format!("whsec_{}", hex::encode(raw));
    let enc = st.crypto.encrypt(secret.as_bytes(), app.as_bytes());
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n =
        sqlx::query("UPDATE apps SET webhook_secret_enc = $2, updated_at = now() WHERE id = $1")
            .bind(app)
            .bind(enc)
            .execute(&mut *tx)
            .await
            .map_err(db)?
            .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found());
    }
    audit_tx(
        &mut tx,
        &a.email,
        "app.webhook_secret.rotate",
        ("app", &app.to_string()),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(SecretCreated { secret }))
}

#[derive(sqlx::FromRow)]
struct NodeRow {
    id: Uuid,
    name: String,
    access_client_id: String,
    os: Option<String>,
    agent_version: Option<String>,
    enabled: bool,
    revoked_at: Option<time::OffsetDateTime>,
    last_seen_at: Option<time::OffsetDateTime>,
}

macro_rules! node_cols {
    () => {
        "id, name, access_client_id, os, agent_version, enabled, revoked_at, last_seen_at"
    };
}

impl From<NodeRow> for NodeView {
    fn from(r: NodeRow) -> Self {
        Self {
            id: r.id,
            name: r.name,
            access_client_id: r.access_client_id,
            os: r.os,
            agent_version: r.agent_version,
            enabled: r.enabled,
            revoked: r.revoked_at.is_some(),
            last_seen_at: r.last_seen_at.map(fmt_ts),
        }
    }
}

async fn create_node(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    ApiJson(r): ApiJson<CreateNode>,
) -> Result<(StatusCode, Json<NodeCreated>), ApiError> {
    check_client_id(&r.access_client_id)?;
    let k = keys::generate(KeyKind::Node);
    let mut tx = st.pool.begin().await.map_err(db)?;
    let row: NodeRow = sqlx::query_as(concat!(
        "INSERT INTO nodes (name, access_client_id, token_prefix, token_hash) VALUES ($1, $2, $3, $4) RETURNING ",
        node_cols!()
    ))
    .bind(&r.name)
    .bind(&r.access_client_id)
    .bind(&k.prefix)
    .bind(&k.hash)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    audit_tx(
        &mut tx,
        &a.email,
        "node.create",
        ("node", &row.id.to_string()),
        json!({ "name": row.name }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok((
        StatusCode::CREATED,
        Json(NodeCreated {
            node: row.into(),
            token: k.display,
        }),
    ))
}

async fn list_nodes(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<NodeView>>, ApiError> {
    let rows: Vec<NodeRow> = sqlx::query_as(concat!(
        "SELECT ",
        node_cols!(),
        " FROM nodes ORDER BY name"
    ))
    .fetch_all(&st.pool)
    .await
    .map_err(db)?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

async fn rotate_node_token(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let k = keys::generate(KeyKind::Node);
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query(
        "UPDATE nodes SET token_prefix = $2, token_hash = $3 WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(&k.prefix)
    .bind(&k.hash)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found());
    }
    audit_tx(
        &mut tx,
        &a.email,
        "node.token.rotate",
        ("node", &id.to_string()),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(json!({ "token": k.display })))
}

async fn revoke_node(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query("UPDATE nodes SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found());
    }
    audit_tx(
        &mut tx,
        &a.email,
        "node.revoke",
        ("node", &id.to_string()),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    st.hub.drop_node(id); // closes its AI socket
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdminJobQuery {
    app_id: Option<Uuid>,
    state: Option<String>,
    job_type: Option<String>,
    limit: Option<i64>,
}

async fn list_jobs(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
    Query(q): Query<AdminJobQuery>,
) -> Result<Json<JobList>, ApiError> {
    let jobs = queue::list_jobs(
        &st.pool,
        &queue::JobFilter {
            app_id: q.app_id,
            state: q.state,
            job_type: q.job_type,
            before: None,
            limit: q.limit.unwrap_or(50),
        },
    )
    .await?;
    let ids: Vec<Uuid> = jobs.iter().map(|j| j.id).collect();
    let blobs = queue::output_blobs(&st.pool, &ids).await?;
    Ok(Json(JobList {
        jobs: jobs.iter().map(|j| super::job_view(j, &blobs)).collect(),
        next_cursor: None,
    }))
}

async fn list_dlq(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<serde_json::Value>, ApiError> {
    let rows = queue::list_dead(&st.pool, 200).await?;
    Ok(Json(json!(rows.iter().map(|d| json!({
        "job_id": d.job_id, "app_id": d.app_id, "job_type": d.job_type, "attempt": d.attempt,
        "died_at": fmt_ts(d.died_at), "last_error": d.last_error, "error_history": d.error_history,
    })).collect::<Vec<_>>())))
}

async fn replay(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    queue::replay_dead(&st.pool, id, &a.email).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn discard(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    queue::discard_dead(&st.pool, id, &a.email).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn patch_job_type(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(name): Path<String>,
    ApiJson(p): ApiJson<PatchJobType>,
) -> Result<StatusCode, ApiError> {
    if let Some(img) = &p.image
        && !img.is_empty()
        && !img.contains("@sha256:")
    {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_image",
            "image must be digest-pinned (name@sha256:...)",
        ));
    }
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query(
        "UPDATE job_types SET image = COALESCE(NULLIF($2, ''), image), timeout_secs = COALESCE($3, timeout_secs), \
           mem_mb = COALESCE($4, mem_mb), cpu_millis = COALESCE($5, cpu_millis), \
           max_concurrency = COALESCE($6, max_concurrency), max_attempts = COALESCE($7, max_attempts), \
           enabled = COALESCE($8, enabled) WHERE name = $1",
    )
    .bind(&name)
    .bind(&p.image)
    .bind(p.timeout_secs)
    .bind(p.mem_mb)
    .bind(p.cpu_millis)
    .bind(p.max_concurrency)
    .bind(p.max_attempts)
    .bind(p.enabled)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found());
    }
    audit_tx(
        &mut tx,
        &a.email,
        "job_type.update",
        ("job_type", &name),
        json!(p),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditQuery {
    limit: Option<i64>,
}

async fn list_audit(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
    Query(q): Query<AuditQuery>,
) -> Result<Json<Vec<AuditView>>, ApiError> {
    #[derive(sqlx::FromRow)]
    struct AuditRow {
        id: i64,
        ts: time::OffsetDateTime,
        actor_type: String,
        actor_id: String,
        action: String,
        target_type: Option<String>,
        target_id: Option<String>,
        details: serde_json::Value,
    }
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT id, ts, actor_type, actor_id, action, target_type, target_id, details FROM audit_log ORDER BY id DESC LIMIT $1",
    )
    .bind(q.limit.unwrap_or(100).clamp(1, 500))
    .fetch_all(&st.pool)
    .await
    .map_err(db)?;
    Ok(Json(
        rows.into_iter()
            .map(|r| AuditView {
                id: r.id,
                ts: fmt_ts(r.ts),
                actor_type: r.actor_type,
                actor_id: r.actor_id,
                action: r.action,
                target_type: r.target_type,
                target_id: r.target_id,
                details: r.details,
            })
            .collect(),
    ))
}
