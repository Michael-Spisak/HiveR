//! Agent side of commands and releases.

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::Response,
    routing::{get, post},
};
use hiver_core::{
    api::cmd::AckRequest,
    release::{Manifest, Version},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::admin::db;
use crate::{app::AppState, auth::NodeAuth, error::ApiError, extract::ApiJson, osrun::RunError};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/commands/{id}/ack", post(ack))
        .route("/release/latest", get(latest))
        .route("/release/{version}/download", get(download))
}

async fn ack(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
    Path(id): Path<Uuid>,
    ApiJson(b): ApiJson<AckRequest>,
) -> Result<StatusCode, ApiError> {
    if !matches!(b.state.as_str(), "acked" | "failed")
        || b.result
            .as_ref()
            .is_some_and(|r| r.to_string().len() > 64 * 1024)
    {
        return Err(ApiError::bad_request("bad ack"));
    }
    match crate::osrun::ack(&st.pool, node.node_id, id, &b.state, b.result).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(ApiError::not_found()),
        Err(RunError::Db(e)) => Err(db(e)),
        Err(e) => Err(ApiError::new(
            StatusCode::CONFLICT,
            "invalid_state",
            e.to_string(),
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    os: String,
    arch: String,
}

/// Newest release for this target. Version order is numeric, not alphabetical.
async fn latest(
    State(st): State<AppState>,
    NodeAuth(_): NodeAuth,
    Query(t): Query<Target>,
) -> Result<Json<Value>, ApiError> {
    let rows: Vec<(String, Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT version, sha256, signature FROM agent_releases WHERE os = $1 AND arch = $2",
    )
    .bind(&t.os)
    .bind(&t.arch)
    .fetch_all(&st.pool)
    .await
    .map_err(db)?;
    let best = rows
        .into_iter()
        .filter_map(|r| Some((Version::parse(&r.0)?, r)))
        .max_by_key(|(v, _)| *v)
        .map(|(_, r)| r);
    let (version, sha, sig) = best.ok_or_else(ApiError::not_found)?;
    let m = Manifest {
        version,
        os: t.os,
        arch: t.arch,
        sha256: hex::encode(sha),
        signature: hex::encode(sig),
    };
    let rot: Vec<(Vec<u8>, Vec<u8>)> =
        sqlx::query_as("SELECT new_key, signature FROM release_rotations ORDER BY id")
            .fetch_all(&st.pool)
            .await
            .map_err(db)?;
    let rotations: Vec<hiver_core::release::Rotation> = rot
        .into_iter()
        .map(|(k, s)| hiver_core::release::Rotation {
            new_key: hex::encode(k),
            signature: hex::encode(s),
        })
        .collect();
    Ok(Json(
        json!({ "manifest": m, "rotations": rotations, "download": format!("/v1/agent/release/{}/download?os={}&arch={}", m.version, m.os, m.arch) }),
    ))
}

async fn download(
    State(st): State<AppState>,
    NodeAuth(_): NodeAuth,
    Path(version): Path<String>,
    Query(t): Query<Target>,
) -> Result<Response, ApiError> {
    let r: Option<(Vec<u8>,)> = sqlx::query_as(
        "SELECT file FROM agent_releases WHERE version = $1 AND os = $2 AND arch = $3",
    )
    .bind(&version)
    .bind(&t.os)
    .bind(&t.arch)
    .fetch_optional(&st.pool)
    .await
    .map_err(db)?;
    let (bin,) = r.ok_or_else(ApiError::not_found)?;
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(bin))
        .map_err(|_| ApiError::not_found())
}
