//! Routes for role `worker`. Every route needs a node identity (its node token).

use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use hiver_core::{
    api::agent::{
        BlobCreated, ClaimRequest, ClaimResponse, ClaimedJob, CompleteRequest, FailRequest,
        FailResponse, HeartbeatRequest, HeartbeatResponse, InputBlob, RegisterRequest,
        RegisterResponse,
    },
    api::ai::PlacementSpec,
    job::{FailKind, types::registry},
};
use serde_json::json;
use uuid::Uuid;

use super::{app::blob_response, lease_header};
use crate::{
    app::AppState,
    auth::NodeAuth,
    blobs::BlobError,
    error::ApiError,
    extract::ApiJson,
    queue::{self, ClaimRequest as QClaim, FailReport, QueueError},
};

const MAX_WAIT_SECS: u32 = 25;
const MAX_SLOTS: i32 = 64;
const MAX_TYPES: usize = 32;
const MAX_ACTIVE: usize = 256;
const MAX_MODELS: usize = 16;
const MAX_OUTPUTS_PER_JOB: i64 = 8;

pub fn routes(blob_limit: usize) -> Router<AppState> {
    Router::new()
        .route("/me", axum::routing::get(me))
        .route("/bundle", axum::routing::get(bundle))
        .route("/register", post(register))
        .route("/claim", post(claim))
        .route("/heartbeat", post(heartbeat))
        .merge(super::agent_cmd::routes())
        .route("/ws", axum::routing::get(super::ws::upgrade))
        .route("/jobs/{id}/complete", post(complete))
        .route("/jobs/{id}/fail", post(fail))
        .route(
            "/jobs/{id}/blobs",
            post(upload_output).layer(DefaultBodyLimit::max(blob_limit)),
        )
        .route(
            "/jobs/{id}/inputs/{blob}",
            axum::routing::get(download_input),
        )
}

/// Models this node should have: enabled catalog entries with a placement on it.
async fn placements(st: &AppState, node_id: Uuid) -> Result<Vec<PlacementSpec>, ApiError> {
    #[derive(sqlx::FromRow)]
    struct PlRow {
        name: String,
        kind: String,
        file_url: String,
        sha256: Vec<u8>,
        size_bytes: i64,
        ctx_size: i32,
        gpu_layers: i32,
    }
    let rows: Vec<PlRow> = sqlx::query_as(
        "SELECT m.name, m.kind, m.file_url, m.sha256, m.size_bytes, p.ctx_size, p.gpu_layers \
         FROM model_placements p JOIN models m ON m.id = p.model_id WHERE p.node_id = $1 AND m.enabled ORDER BY m.name",
    )
    .bind(node_id)
    .fetch_all(&st.pool)
    .await
    .map_err(db)?;
    Ok(rows
        .into_iter()
        .map(|r| PlacementSpec {
            name: r.name,
            kind: r.kind,
            file_url: r.file_url,
            sha256: hex::encode(r.sha256),
            size_bytes: u64::try_from(r.size_bytes).unwrap_or(0),
            ctx_size: u32::try_from(r.ctx_size).unwrap_or(4096),
            gpu_layers: u32::try_from(r.gpu_layers).unwrap_or(0),
        })
        .collect())
}

fn db(e: sqlx::Error) -> ApiError {
    QueueError::from(e).into()
}

async fn register(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
    ApiJson(req): ApiJson<RegisterRequest>,
) -> Result<Json<RegisterResponse>, ApiError> {
    let ok = |s: &str, max: usize| {
        !s.is_empty() && s.len() <= max && s.bytes().all(|b| (0x20..0x7f).contains(&b))
    };
    if !(ok(&req.agent_version, 32) && ok(&req.os, 16) && ok(&req.arch, 16))
        || req.job_types.len() > MAX_TYPES
        || !matches!(req.os.as_str(), "linux" | "windows" | "macos")
    {
        return Err(ApiError::bad_request("invalid registration"));
    }
    let accepted = queue::register_node(
        &st.pool,
        node.node_id,
        &req.agent_version,
        &req.os,
        &req.arch,
        req.cpu_cores,
        &req.job_types,
    )
    .await?;
    crate::osrun::after_register(&st.pool, node.node_id)
        .await
        .map_err(|e| match e {
            crate::osrun::RunError::Db(e) => db(e),
            _ => ApiError::bad_request("update run state"),
        })?;
    Ok(Json(RegisterResponse {
        node_id: node.node_id,
        heartbeat_secs: u32::try_from((st.lease_secs / 4).max(1)).unwrap_or(15),
        lease_secs: u32::try_from(st.lease_secs).unwrap_or(60),
        accepted_job_types: accepted,
    }))
}

async fn claim(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
    ApiJson(req): ApiJson<ClaimRequest>,
) -> Result<Response, ApiError> {
    if !(0..=MAX_SLOTS).contains(&req.free_slots) {
        return Err(ApiError::bad_request("free_slots out of range"));
    }
    if req.job_types.len() > MAX_TYPES || req.job_types.iter().any(|t| t.is_empty() || t.len() > 64)
    {
        return Err(ApiError::bad_request("invalid job_types"));
    }
    // Gate: the server decides, whatever the agent thinks. Closed, paused or draining: nothing to claim.
    match crate::schedule::gate(&st.pool, node.node_id)
        .await
        .map_err(db)?
    {
        Some(s) if s.allows_work() => {}
        _ => return Ok(StatusCode::NO_CONTENT.into_response()),
    }
    // Gate: only types this node registered for.
    let types = queue::node_supports(&st.pool, node.node_id, &req.job_types).await?;

    let deadline =
        Instant::now() + Duration::from_secs(u64::from(req.wait_secs.min(MAX_WAIT_SECS)));
    let jobs = loop {
        let jobs = if req.free_slots > 0 && !types.is_empty() {
            queue::claim(
                &st.pool,
                QClaim {
                    node_id: node.node_id,
                    job_types: types.clone(),
                    free_slots: req.free_slots,
                    lease_secs: st.lease_secs,
                },
            )
            .await?
        } else {
            Vec::new()
        };
        if !jobs.is_empty() || Instant::now() >= deadline {
            break jobs;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };

    let mut out = Vec::with_capacity(jobs.len());
    for j in jobs {
        let (timeout_secs, mem_mb, cpu_millis, image): (i32, i32, i32, Option<String>) =
            sqlx::query_as(
                "SELECT timeout_secs, mem_mb, cpu_millis, image FROM job_types WHERE name = $1",
            )
            .bind(&j.job_type)
            .fetch_one(&st.pool)
            .await
            .map_err(db)?;
        let inputs: Vec<(Uuid, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT b.id, b.sha256, b.size_bytes FROM job_inputs i JOIN blobs b ON b.id = i.blob_id WHERE i.job_id = $1",
        )
        .bind(j.id)
        .fetch_all(&st.pool)
        .await
        .map_err(db)?;
        out.push(ClaimedJob {
            id: j.id,
            job_type: j.job_type,
            params: j.params,
            attempt: j.attempt,
            lease_token: j.lease_token.ok_or_else(|| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "internal error",
                )
            })?,
            timeout_secs,
            mem_mb,
            cpu_millis,
            image,
            inputs: inputs
                .into_iter()
                .map(|(blob_id, h, size)| InputBlob {
                    blob_id,
                    sha256: hex::encode(h),
                    size,
                })
                .collect(),
        });
    }
    Ok(Json(ClaimResponse { jobs: out }).into_response())
}

async fn heartbeat(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
    ApiJson(req): ApiJson<HeartbeatRequest>,
) -> Result<Json<HeartbeatResponse>, ApiError> {
    if req.active_jobs.len() > MAX_ACTIVE {
        return Err(ApiError::bad_request("too many active jobs"));
    }
    let active: Vec<(Uuid, Uuid)> = req
        .active_jobs
        .iter()
        .map(|a| (a.id, a.lease_token))
        .collect();
    let r = queue::heartbeat(&st.pool, node.node_id, &active, st.lease_secs).await?;
    if let Some(m) = &req.metrics {
        queue::record_metrics(&st.pool, node.node_id, m).await?;
    }
    if req.models.len() > MAX_MODELS {
        return Err(ApiError::bad_request("too many models"));
    }
    for m in &req.models {
        if !matches!(
            m.state.as_str(),
            "downloading" | "loading" | "loaded" | "error"
        ) {
            return Err(ApiError::bad_request("bad model state"));
        }
        let err = m
            .error
            .as_deref()
            .map(|e| e.chars().take(300).collect::<String>());
        sqlx::query(
            "UPDATE model_placements p SET actual_state = $3, error = $4, updated_at = now() \
             FROM models m WHERE m.id = p.model_id AND p.node_id = $1 AND m.name = $2",
        )
        .bind(node.node_id)
        .bind(&m.name)
        .bind(&m.state)
        .bind(err)
        .execute(&st.pool)
        .await
        .map_err(db)?;
    }
    sqlx::query("UPDATE nodes SET off_hours = $2 WHERE id = $1")
        .bind(node.node_id)
        .bind(req.off_hours)
        .execute(&st.pool)
        .await
        .map_err(db)?;
    let spec = crate::schedule::load_spec(&st.pool, node.node_id)
        .await
        .map_err(db)?;
    let sched_state = match &spec {
        Some(sp) => Some(
            crate::schedule::state_of(&st.pool, sp)
                .await
                .map_err(db)?
                .name()
                .to_owned(),
        ),
        None => None,
    };
    crate::osrun::advance_drained(&st.pool, node.node_id, req.active_jobs.len())
        .await
        .map_err(|e| match e {
            crate::osrun::RunError::Db(e) => db(e),
            _ => ApiError::bad_request("update run state"),
        })?;
    let commands = crate::osrun::deliver(&st.pool, node.node_id)
        .await
        .map_err(db)?;
    Ok(Json(HeartbeatResponse {
        commands,
        schedule: spec,
        schedule_state: sched_state,
        extended: r.extended,
        lost: r.lost,
        cancel: r.cancel,
        lease_secs: u32::try_from(st.lease_secs).unwrap_or(60),
        placements: placements(&st, node.node_id).await?,
    }))
}

async fn complete(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
    Path(id): Path<Uuid>,
    ApiJson(req): ApiJson<CompleteRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (_, job_type) = queue::lease_holder(&st.pool, id, req.lease_token, node.node_id)
        .await?
        .ok_or(QueueError::LeaseLost)?;

    // Validate what the agent sent before storing it (OWASP API10).
    let invalid =
        |why: String| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_result", why);
    let mut problem = None;
    if let (Some(result), Some(def)) = (&req.result, registry().get(&job_type))
        && let Err(p) = def.validate_result(result)
    {
        problem = Some(p.join("; "));
    }
    if problem.is_none() && !req.output_blobs.is_empty() {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM blobs WHERE id = ANY($1) AND job_id = $2 AND kind = 'output'",
        )
        .bind(&req.output_blobs)
        .bind(id)
        .fetch_one(&st.pool)
        .await
        .map_err(db)?;
        if usize::try_from(n).unwrap_or(0) != req.output_blobs.len() {
            problem = Some("unknown output blob".into());
        }
    }
    if let Some(why) = problem {
        // Record it as a failed, retryable attempt so the job is not stuck.
        queue::fail(
            &st.pool,
            id,
            req.lease_token,
            FailReport {
                kind: FailKind::Internal,
                retryable: true,
                exit_code: None,
                message: format!("invalid result: {why}"),
            },
        )
        .await?;
        return Err(invalid(why));
    }
    queue::complete(&st.pool, id, req.lease_token, req.result).await?;
    Ok(Json(json!({})))
}

async fn fail(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
    Path(id): Path<Uuid>,
    ApiJson(req): ApiJson<FailRequest>,
) -> Result<Json<FailResponse>, ApiError> {
    queue::lease_holder(&st.pool, id, req.lease_token, node.node_id)
        .await?
        .ok_or(QueueError::LeaseLost)?;
    let state = queue::fail(
        &st.pool,
        id,
        req.lease_token,
        FailReport {
            kind: req.kind,
            retryable: req.retryable && req.kind != FailKind::Canceled,
            exit_code: req.exit_code,
            message: req.message,
        },
    )
    .await?;
    Ok(Json(FailResponse {
        state: state.to_string(),
    }))
}

/// Who am I, and have I reported lately? The installer checks the token and the result with this.
async fn me(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (name, seen): (String, Option<i64>) = sqlx::query_as(
        "SELECT name, extract(epoch FROM now() - last_seen_at)::bigint FROM nodes WHERE id = $1",
    )
    .bind(node.node_id)
    .fetch_one(&st.pool)
    .await
    .map_err(db)?;
    Ok(Json(json!({ "name": name, "seen_secs_ago": seen })))
}

/// The agent and its installer files, built on the server by `deploy/server/update.sh`.
async fn bundle(State(st): State<AppState>, NodeAuth(_): NodeAuth) -> Result<Response, ApiError> {
    let path = st.node_bundle.as_deref().ok_or_else(ApiError::not_found)?;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| ApiError::not_found())?;
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/gzip")],
        Body::from_stream(tokio_util::io::ReaderStream::new(file)),
    )
        .into_response())
}

/// Agent uploads an output file for a job it holds the lease on.
async fn upload_output(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
    Path(job): Path<Uuid>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<BlobCreated>), ApiError> {
    let lease = lease_header(&headers)?;
    let (app_id, job_type) = queue::lease_holder(&st.pool, job, lease, node.node_id)
        .await?
        .ok_or(QueueError::LeaseLost)?;
    let (have,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM blobs WHERE job_id = $1 AND kind = 'output'")
            .bind(job)
            .fetch_one(&st.pool)
            .await
            .map_err(db)?;
    if have >= MAX_OUTPUTS_PER_JOB {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "limit_reached",
            "too many output blobs",
        ));
    }
    let name = headers
        .get("x-blob-name")
        .map(|v| {
            v.to_str()
                .ok()
                .filter(|n| hiver_core::job::types::is_file_name(n))
                .ok_or_else(|| ApiError::bad_request("bad x-blob-name"))
        })
        .transpose()?;
    let days = registry()
        .get(&job_type)
        .map_or(30, |d| d.defaults.output_days);
    let stored = st
        .blobs
        .write(Box::pin(body.into_data_stream()))
        .await
        .map_err(|e| match e {
            BlobError::TooLarge => ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "blob too large",
            ),
            BlobError::Interrupted => ApiError::bad_request("upload interrupted"),
            BlobError::Io(e) => {
                tracing::error!(error = %e, "blob write failed");
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "internal error",
                )
            }
        })?;
    sqlx::query(
        "INSERT INTO blobs (id, app_id, job_id, kind, sha256, size_bytes, rel_path, name, expires_at) \
         VALUES ($1, $2, $3, 'output', $4, $5, $6, $7, now() + make_interval(days => $8))",
    )
    .bind(stored.id)
    .bind(app_id)
    .bind(job)
    .bind(&stored.sha256)
    .bind(stored.size)
    .bind(&stored.rel_path)
    .bind(name)
    .bind(days)
    .execute(&st.pool)
    .await
    .map_err(db)?;
    Ok((
        StatusCode::CREATED,
        Json(BlobCreated {
            id: stored.id,
            size: stored.size,
            sha256: hex::encode(&stored.sha256),
        }),
    ))
}

/// Agent downloads an input of a job it holds the lease on. Other blobs are not reachable.
async fn download_input(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
    Path((job, blob)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let lease = lease_header(&headers)?;
    queue::lease_holder(&st.pool, job, lease, node.node_id)
        .await?
        .ok_or(QueueError::LeaseLost)?;
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT b.rel_path, b.size_bytes FROM job_inputs i JOIN blobs b ON b.id = i.blob_id \
         WHERE i.job_id = $1 AND i.blob_id = $2 AND b.expires_at > now()",
    )
    .bind(job)
    .bind(blob)
    .fetch_optional(&st.pool)
    .await
    .map_err(db)?;
    let (rel, size) = row.ok_or_else(ApiError::not_found)?;
    blob_response(&st, &rel, size).await
}
