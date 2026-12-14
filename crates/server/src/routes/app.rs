//! Routes for role `app`: jobs and blobs. Every query is scoped to the caller's app id.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hiver_core::{
    api::{
        agent::BlobCreated,
        app::{CreateJobRequest, JobList, JobTypeView, JobView},
    },
    job::types::registry,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{job_view, make_cursor, parse_cursor};
use crate::{
    app::AppState,
    auth::AppAuth,
    blobs::BlobError,
    error::ApiError,
    extract::ApiJson,
    queue::{self, Created, JobFilter, NewJob, QueueError},
};

/// Unlinked input blobs one app may hold at a time.
const MAX_PENDING_INPUTS: i64 = 200;

pub fn routes(blob_limit: usize) -> Router<AppState> {
    Router::new()
        .route("/jobs", post(create_job).get(list_jobs))
        .route("/jobs/{id}", get(get_job).delete(purge_job))
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/job-types", get(job_types))
        .route(
            "/blobs",
            post(upload_blob).layer(DefaultBodyLimit::max(blob_limit)),
        )
        .route("/blobs/{id}", get(download_blob))
}

/// Same JSON, same bytes, whatever the key order: the idempotency check compares these.
fn canonical(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Object(m) => {
            let sorted: BTreeMap<_, _> = m.iter().collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| format!("{}:{}", serde_json::Value::String(k.clone()), canonical(v)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        serde_json::Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

fn idempotency_key(h: &HeaderMap) -> Result<String, ApiError> {
    let k = h
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if k.is_empty() || k.len() > 128 || !k.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(ApiError::bad_request(
            "Idempotency-Key header required (1-128 visible ASCII characters)",
        ));
    }
    Ok(k.to_owned())
}

async fn create_job(
    State(st): State<AppState>,
    AppAuth(app): AppAuth,
    headers: HeaderMap,
    ApiJson(req): ApiJson<CreateJobRequest>,
) -> Result<(StatusCode, Json<JobView>), ApiError> {
    let key = idempotency_key(&headers)?;
    let def = registry().get(&req.job_type).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown_job_type",
            "unknown job type",
        )
    })?;
    if !app.allowed_job_types.contains(&req.job_type) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "job_type_not_allowed",
            "this app may not use that job type",
        ));
    }
    def.validate_params(&req.params).map_err(|p| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_params",
            p.join("; "),
        )
    })?;
    let priority = req.priority.unwrap_or(5);
    if !(0..=9).contains(&priority) {
        return Err(ApiError::bad_request("priority must be 0-9"));
    }

    let hash = Sha256::digest(
        format!("{}|{}|{priority}", req.job_type, canonical(&req.params)).as_bytes(),
    )
    .to_vec();
    let created = queue::create_job(
        &st.pool,
        NewJob {
            app_id: app.app_id,
            job_type: req.job_type.clone(),
            inputs: def.blob_ids(&req.params),
            params: req.params,
            idempotency_key: key,
            request_hash: hash,
            priority,
        },
    )
    .await?;
    let (status, job) = match created {
        Created::New(j) => (StatusCode::CREATED, j),
        Created::Existing(j) => (StatusCode::OK, j),
    };
    Ok((status, Json(job_view(&job, &[]))))
}

async fn get_job(
    State(st): State<AppState>,
    AppAuth(app): AppAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<JobView>, ApiError> {
    let job = queue::get_job(&st.pool, id, Some(app.app_id))
        .await?
        .ok_or_else(ApiError::not_found)?;
    let blobs = queue::output_blobs(&st.pool, &[id]).await?;
    Ok(Json(job_view(&job, &blobs)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    state: Option<String>,
    job_type: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

async fn list_response(
    st: &AppState,
    app_id: Option<Uuid>,
    q: ListQuery,
) -> Result<JobList, ApiError> {
    let before = match &q.cursor {
        Some(c) => Some(parse_cursor(c).ok_or_else(|| ApiError::bad_request("bad cursor"))?),
        None => None,
    };
    let limit = q.limit.unwrap_or(50).clamp(1, 100);
    if let Some(s) = &q.state
        && s.parse::<hiver_core::job::JobState>().is_err()
    {
        return Err(ApiError::bad_request("unknown state"));
    }
    let mut jobs = queue::list_jobs(
        &st.pool,
        &JobFilter {
            app_id,
            state: q.state,
            job_type: q.job_type,
            before,
            limit: limit + 1,
        },
    )
    .await?;
    let next_cursor = (i64::try_from(jobs.len()).unwrap_or(0) > limit).then(|| {
        jobs.truncate(usize::try_from(limit).unwrap_or(50));
        jobs.last().map(make_cursor)
    });
    let ids: Vec<Uuid> = jobs.iter().map(|j| j.id).collect();
    let blobs = queue::output_blobs(&st.pool, &ids).await?;
    Ok(JobList {
        jobs: jobs.iter().map(|j| job_view(j, &blobs)).collect(),
        next_cursor: next_cursor.flatten(),
    })
}

async fn list_jobs(
    State(st): State<AppState>,
    AppAuth(app): AppAuth,
    Query(q): Query<ListQuery>,
) -> Result<Json<JobList>, ApiError> {
    Ok(Json(list_response(&st, Some(app.app_id), q).await?))
}

async fn cancel_job(
    State(st): State<AppState>,
    AppAuth(app): AppAuth,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let state = queue::cancel_job(&st.pool, app.app_id, id).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "state": state.as_str() })),
    ))
}

/// Delete a finished job and its files now, without waiting for them to expire.
async fn purge_job(
    State(st): State<AppState>,
    AppAuth(app): AppAuth,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    for rel in queue::purge_job(&st.pool, app.app_id, id).await? {
        st.blobs.remove(&rel).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn job_types(
    State(st): State<AppState>,
    AppAuth(app): AppAuth,
) -> Result<Json<Vec<JobTypeView>>, ApiError> {
    let limits: Vec<(String, i32)> =
        sqlx::query_as("SELECT name, timeout_secs FROM job_types WHERE enabled")
            .fetch_all(&st.pool)
            .await
            .map_err(QueueError::from)?;
    Ok(Json(
        registry()
            .all()
            .iter()
            .filter(|d| app.allowed_job_types.iter().any(|t| t == d.name))
            .filter_map(|d| {
                let timeout = limits.iter().find(|l| l.0 == d.name)?.1;
                Some(JobTypeView {
                    name: d.name.into(),
                    description: d.description.into(),
                    params_schema: d.params_schema.clone(),
                    timeout_secs: timeout,
                })
            })
            .collect(),
    ))
}

async fn upload_blob(
    State(st): State<AppState>,
    AppAuth(app): AppAuth,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<BlobCreated>), ApiError> {
    let too_big = || {
        ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "blob too large",
        )
    };
    let declared: u64 = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::LENGTH_REQUIRED,
                "length_required",
                "Content-Length required",
            )
        })?;
    if declared > st.blobs.max_bytes {
        return Err(too_big());
    }
    let (pending,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM blobs b WHERE b.app_id = $1 AND b.kind = 'input' AND b.expires_at > now() \
           AND NOT EXISTS (SELECT 1 FROM job_inputs i WHERE i.blob_id = b.id)",
    )
    .bind(app.app_id)
    .fetch_one(&st.pool)
    .await
    .map_err(QueueError::from)?;
    if pending >= MAX_PENDING_INPUTS {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "limit_reached",
            "too many unused uploads",
        ));
    }

    let stored = st
        .blobs
        .write(Box::pin(body.into_data_stream()))
        .await
        .map_err(|e| match e {
            BlobError::TooLarge => too_big(),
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
        "INSERT INTO blobs (id, app_id, kind, sha256, size_bytes, rel_path, expires_at) \
         VALUES ($1, $2, 'input', $3, $4, $5, now() + interval '24 hours')",
    )
    .bind(stored.id)
    .bind(app.app_id)
    .bind(&stored.sha256)
    .bind(stored.size)
    .bind(&stored.rel_path)
    .execute(&st.pool)
    .await
    .map_err(QueueError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(BlobCreated {
            id: stored.id,
            size: stored.size,
            sha256: hex::encode(&stored.sha256),
        }),
    ))
}

/// Stream a stored blob. Shared with the agent routes.
pub async fn blob_response(st: &AppState, rel_path: &str, size: i64) -> Result<Response, ApiError> {
    let content = st
        .blobs
        .read(rel_path)
        .await
        .map_err(|_| ApiError::not_found())?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CONTENT_DISPOSITION, "attachment".to_owned()),
        ],
        Body::from_stream(content),
    )
        .into_response())
}

async fn download_blob(
    State(st): State<AppState>,
    AppAuth(app): AppAuth,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT rel_path, size_bytes FROM blobs WHERE id = $1 AND app_id = $2 AND expires_at > now()")
            .bind(id)
            .bind(app.app_id)
            .fetch_optional(&st.pool)
            .await
            .map_err(QueueError::from)?;
    let (rel, size) = row.ok_or_else(ApiError::not_found)?;
    blob_response(&st, &rel, size).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_ignores_key_order_but_not_values() {
        assert_eq!(
            canonical(&json!({"b": 1, "a": {"y": 2, "x": [1, {"d": 1, "c": 2}]}})),
            canonical(&json!({"a": {"x": [1, {"c": 2, "d": 1}], "y": 2}, "b": 1}))
        );
        assert_ne!(canonical(&json!({"a": 1})), canonical(&json!({"a": 2})));
        assert_ne!(canonical(&json!({"a": "1"})), canonical(&json!({"a": 1})));
    }
}
