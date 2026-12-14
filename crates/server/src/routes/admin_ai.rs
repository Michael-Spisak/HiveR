//! Admin routes for the model catalog and placements.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get, patch, post},
};
use hiver_core::{
    api::admin::{CreateModel, CreatePlacement, ModelView, PatchNode, PlacementView},
    fit::{Fit, Verdict},
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::admin::{audit_tx, db};
use crate::{
    ai::{self, FitError, ModelRow},
    app::AppState,
    auth::AdminAuth,
    error::ApiError,
    extract::ApiJson,
    model_cols, ssrf,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/models", post(create_model).get(list_models))
        .route("/models/{id}", patch(set_model_enabled))
        .route("/models/{id}/fit", get(fit))
        .route("/placements", post(create_placement).get(list_placements))
        .route("/placements/{id}", delete(delete_placement))
        .route("/nodes/{id}", patch(patch_node))
}

fn view(m: &ModelRow) -> ModelView {
    ModelView {
        id: m.id,
        name: m.name.clone(),
        kind: m.kind.clone(),
        file_url: m.file_url.clone(),
        sha256: hex::encode(&m.sha256),
        size_bytes: m.size_bytes,
        n_layers: m.n_layers,
        default_ctx: m.default_ctx,
        license: m.license.clone(),
        enabled: m.enabled,
    }
}

fn invalid(why: &'static str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_model", why)
}

async fn create_model(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    ApiJson(r): ApiJson<CreateModel>,
) -> Result<(StatusCode, Json<ModelView>), ApiError> {
    if !matches!(r.kind.as_str(), "chat" | "embed") {
        return Err(invalid("kind must be chat or embed"));
    }
    let url =
        ssrf::parse_url(&r.file_url).map_err(|_| invalid("file_url must be a plain https URL"))?;
    if url.domain().is_none() {
        return Err(invalid("file_url must use a host name, not an IP address"));
    }
    let host = url.host_str().unwrap_or_default().to_owned();
    let sha = hex::decode(&r.sha256)
        .ok()
        .filter(|b| b.len() == 32)
        .ok_or_else(|| invalid("sha256 must be 64 hex characters"))?;
    if r.size_bytes <= 0 || r.size_bytes > 64 * 1024 * 1024 * 1024 {
        return Err(invalid("size_bytes out of range"));
    }
    let mut tx = st.pool.begin().await.map_err(db)?;
    let row: ModelRow = sqlx::query_as(concat!(
        "INSERT INTO models (name, kind, file_url, source_host, sha256, size_bytes, n_layers, kv_bytes_per_token, default_ctx, compute_buffer_mb, license) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, COALESCE($9, 4096), COALESCE($10, 512), $11) RETURNING ",
        model_cols!()
    ))
    .bind(&r.name)
    .bind(&r.kind)
    .bind(url.as_str())
    .bind(&host)
    .bind(&sha)
    .bind(r.size_bytes)
    .bind(r.n_layers)
    .bind(r.kv_bytes_per_token)
    .bind(r.default_ctx)
    .bind(r.compute_buffer_mb)
    .bind(&r.license)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    audit_tx(
        &mut tx,
        &a.email,
        "model.create",
        ("model", &row.id.to_string()),
        json!({"name": row.name, "host": host}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok((StatusCode::CREATED, Json(view(&row))))
}

async fn list_models(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<ModelView>>, ApiError> {
    let rows: Vec<ModelRow> = sqlx::query_as(concat!(
        "SELECT ",
        model_cols!(),
        " FROM models ORDER BY name"
    ))
    .fetch_all(&st.pool)
    .await
    .map_err(db)?;
    Ok(Json(rows.iter().map(view).collect()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetEnabled {
    enabled: bool,
}

async fn set_model_enabled(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
    ApiJson(b): ApiJson<SetEnabled>,
) -> Result<StatusCode, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query("UPDATE models SET enabled = $2 WHERE id = $1")
        .bind(id)
        .bind(b.enabled)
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
        "model.update",
        ("model", &id.to_string()),
        json!({"enabled": b.enabled}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_model(st: &AppState, id: Uuid) -> Result<ModelRow, ApiError> {
    sqlx::query_as(concat!(
        "SELECT ",
        model_cols!(),
        " FROM models WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&st.pool)
    .await
    .map_err(db)?
    .ok_or_else(ApiError::not_found)
}

fn fit_err(e: FitError) -> ApiError {
    match e {
        FitError::NoNode => ApiError::not_found(),
        FitError::NoMetrics => ApiError::new(
            StatusCode::CONFLICT,
            "no_metrics",
            "node has not reported memory yet",
        ),
        FitError::Db(e) => db(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FitQuery {
    node_id: Uuid,
    ctx: Option<i32>,
}

async fn fit(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
    Path(id): Path<Uuid>,
    Query(q): Query<FitQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let m = get_model(&st, id).await?;
    let f: Fit = ai::fit_for(&st.pool, &m, q.node_id, q.ctx.unwrap_or(m.default_ctx))
        .await
        .map_err(fit_err)?;
    Ok(Json(json!({ "label": "estimate", "fit": f })))
}

async fn create_placement(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    ApiJson(r): ApiJson<CreatePlacement>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let m = get_model(&st, r.model_id).await?;
    if !m.enabled {
        return Err(invalid("model is disabled"));
    }
    let ctx = r.ctx_size.unwrap_or(m.default_ctx);
    if !(256..=131_072).contains(&ctx) {
        return Err(invalid("ctx_size out of range"));
    }
    let f = ai::fit_for(&st.pool, &m, r.node_id, ctx)
        .await
        .map_err(fit_err)?;
    if f.verdict == Verdict::No {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "does_not_fit",
            format!(
                "estimate: needs {} MiB RAM, {} MiB short; disk ok: {}",
                f.ram_needed_mb, f.missing_mb, f.disk_ok
            ),
        ));
    }
    let verdict = serde_json::to_value(f.verdict)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned));
    let mut tx = st.pool.begin().await.map_err(db)?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO model_placements (model_id, node_id, ctx_size, gpu_layers, fit_verdict) VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(r.model_id)
    .bind(r.node_id)
    .bind(ctx)
    .bind(i32::try_from(f.gpu_layers).unwrap_or(0))
    .bind(verdict)
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?;
    audit_tx(
        &mut tx,
        &a.email,
        "placement.create",
        ("placement", &id.to_string()),
        json!({"model": m.name, "node": r.node_id, "ctx": ctx}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": id, "label": "estimate", "fit": f })),
    ))
}

async fn list_placements(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<PlacementView>>, ApiError> {
    #[derive(sqlx::FromRow)]
    struct PlRow {
        id: Uuid,
        model: String,
        node: String,
        ctx_size: i32,
        gpu_layers: i32,
        actual_state: String,
        fit_verdict: Option<String>,
        error: Option<String>,
    }
    let rows: Vec<PlRow> = sqlx::query_as(
        "SELECT p.id, m.name AS model, n.name AS node, p.ctx_size, p.gpu_layers, p.actual_state, p.fit_verdict, p.error \
         FROM model_placements p JOIN models m ON m.id = p.model_id JOIN nodes n ON n.id = p.node_id ORDER BY m.name, n.name",
    )
    .fetch_all(&st.pool)
    .await
    .map_err(db)?;
    Ok(Json(
        rows.into_iter()
            .map(|r| PlacementView {
                id: r.id,
                model: r.model,
                node: r.node,
                ctx_size: r.ctx_size,
                gpu_layers: r.gpu_layers,
                state: r.actual_state,
                fit_verdict: r.fit_verdict,
                error: r.error,
            })
            .collect(),
    ))
}

/// Removing a placement makes the agent unload the model at its next heartbeat.
async fn delete_placement(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query("DELETE FROM model_placements WHERE id = $1")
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
        "placement.delete",
        ("placement", &id.to_string()),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn patch_node(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
    ApiJson(p): ApiJson<PatchNode>,
) -> Result<StatusCode, ApiError> {
    if p.vram_mb.is_some_and(|v| !(0..=262_144).contains(&v)) {
        return Err(ApiError::bad_request("vram_mb out of range"));
    }
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query(
        "UPDATE nodes SET vram_total_mb = COALESCE($2, vram_total_mb), vram_free_mb = COALESCE($2, vram_free_mb), enabled = COALESCE($3, enabled) \
         WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(p.vram_mb)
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
        "node.update",
        ("node", &id.to_string()),
        json!(p),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::NO_CONTENT)
}
