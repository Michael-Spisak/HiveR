//! Read routes the dashboard needs on top of the admin API.

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::admin::db;
use crate::{app::AppState, auth::AdminAuth, error::ApiError, stats};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/me", get(me))
        .route("/overview", get(overview))
        .route("/recent-jobs", get(recent_jobs))
        .route("/dead", get(dead))
        .route("/node-status", get(node_status))
        .route("/job-types", get(job_types))
}

/// Who is signed in, and the token every change from the browser has to repeat.
async fn me(AdminAuth(a): AdminAuth) -> Json<Value> {
    Json(json!({ "email": a.email, "csrf": a.csrf }))
}

async fn overview(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Value>, ApiError> {
    let p = &st.pool;
    Ok(Json(json!({
        "health": stats::health(p).await.map_err(db)?,
        "totals": stats::totals(p).await.map_err(db)?,
        "queues": stats::queues(p).await.map_err(db)?,
        "running": stats::running(p).await.map_err(db)?,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobsQuery {
    state: Option<String>,
}

async fn recent_jobs(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
    Query(q): Query<JobsQuery>,
) -> Result<Json<Vec<stats::JobRow>>, ApiError> {
    if q.state
        .as_deref()
        .is_some_and(|s| !stats::STATES.contains(&s))
    {
        return Err(ApiError::bad_request("unknown state"));
    }
    Ok(Json(
        stats::jobs(&st.pool, q.state.as_deref())
            .await
            .map_err(db)?,
    ))
}

async fn dead(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<stats::DeadRow>>, ApiError> {
    Ok(Json(stats::dead(&st.pool).await.map_err(db)?))
}

/// Nodes with their load, schedule and what the schedule says right now.
async fn node_status(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<Value>>, ApiError> {
    let mut out = Vec::new();
    for node in stats::nodes(&st.pool).await.map_err(db)? {
        let spec = crate::schedule::load_spec(&st.pool, node.id)
            .await
            .map_err(db)?;
        let state = match &spec {
            Some(s) => Some(crate::schedule::state_of(&st.pool, s).await.map_err(db)?),
            None => None,
        };
        let mut row = json!(node);
        row["schedule"] = json!(spec);
        row["state"] = json!(state);
        out.push(row);
    }
    Ok(Json(out))
}

#[derive(sqlx::FromRow, serde::Serialize)]
struct JobTypeRow {
    name: String,
    image: Option<String>,
    enabled: bool,
    timeout_secs: i32,
    mem_mb: i32,
}

async fn job_types(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<JobTypeRow>>, ApiError> {
    Ok(Json(
        sqlx::query_as(
            "SELECT name, image, enabled, timeout_secs, mem_mb FROM job_types ORDER BY name",
        )
        .fetch_all(&st.pool)
        .await
        .map_err(db)?,
    ))
}
