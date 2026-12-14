//! Admin routes for node schedules: windows, mode, drain.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post, put},
};
use hiver_core::schedule::{self, Mode, Window};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::admin::{audit_tx, db};
use crate::{app::AppState, auth::AdminAuth, error::ApiError, extract::ApiJson, schedule as srv};

const MAX_WINDOWS: usize = 70;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/nodes/{id}/schedule", put(put_schedule).get(get_schedule))
        .route("/nodes/{id}/mode", post(set_mode))
        .route("/nodes/{id}/drain", post(set_drain))
        .route("/schedule/open", get(open))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutSchedule {
    tz: String,
    windows: Vec<Window>,
}

async fn view(st: &AppState, id: Uuid) -> Result<Json<Value>, ApiError> {
    let spec = srv::load_spec(&st.pool, id)
        .await
        .map_err(db)?
        .ok_or_else(ApiError::not_found)?;
    let state = srv::state_of(&st.pool, &spec).await.map_err(db)?;
    Ok(Json(json!({ "spec": spec, "state": state })))
}

async fn get_schedule(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, ApiError> {
    view(&st, id).await
}

async fn put_schedule(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
    ApiJson(b): ApiJson<PutSchedule>,
) -> Result<Json<Value>, ApiError> {
    if b.windows.len() > MAX_WINDOWS {
        return Err(ApiError::bad_request("too many windows"));
    }
    // One validation path for zone and windows: the same function that decides at claim time.
    let probe = schedule::Spec {
        mode: Mode::Auto,
        mode_until: None,
        tz: b.tz.clone(),
        windows: b.windows.clone(),
        draining: false,
    };
    schedule::evaluate(&probe, 0).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query("UPDATE nodes SET tz = $2 WHERE id = $1 AND revoked_at IS NULL")
        .bind(id)
        .bind(&b.tz)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
    if n == 0 {
        return Err(ApiError::not_found());
    }
    sqlx::query("DELETE FROM schedule_windows WHERE node_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
    for w in &b.windows {
        sqlx::query("INSERT INTO schedule_windows (node_id, weekday, start_min, end_min) VALUES ($1, $2, $3, $4)")
            .bind(id)
            .bind(i16::from(w.weekday))
            .bind(i16::try_from(w.start_min).unwrap_or(0))
            .bind(i16::try_from(w.end_min).unwrap_or(1))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    audit_tx(
        &mut tx,
        &a.email,
        "node.schedule",
        ("node", &id.to_string()),
        json!({"tz": b.tz, "windows": b.windows.len()}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    view(&st, id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetMode {
    mode: Mode,
    /// Unix seconds. Past times are refused: they would silently do nothing.
    until: Option<i64>,
}

async fn set_mode(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
    ApiJson(b): ApiJson<SetMode>,
) -> Result<Json<Value>, ApiError> {
    if let Some(u) = b.until {
        if b.mode == Mode::Auto {
            return Err(ApiError::bad_request(
                "until only applies to paused and forced",
            ));
        }
        if u <= srv::now_unix(&st.pool).await.map_err(db)? {
            return Err(ApiError::bad_request("until is in the past"));
        }
    }
    let name = match b.mode {
        Mode::Auto => "auto",
        Mode::Paused => "paused",
        Mode::Forced => "forced",
    };
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query("UPDATE nodes SET mode = $2, mode_until = to_timestamp($3::bigint) WHERE id = $1 AND revoked_at IS NULL")
        .bind(id)
        .bind(name)
        .bind(b.until)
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
        "node.mode",
        ("node", &id.to_string()),
        json!({"mode": name, "until": b.until}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    view(&st, id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetDrain {
    draining: bool,
}

/// Drain: no new work, running jobs get the agent's grace period. `false` lifts it.
async fn set_drain(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
    ApiJson(b): ApiJson<SetDrain>,
) -> Result<Json<Value>, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query("UPDATE nodes SET draining = $2 WHERE id = $1 AND revoked_at IS NULL")
        .bind(id)
        .bind(b.draining)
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
        "node.drain",
        ("node", &id.to_string()),
        json!({"draining": b.draining}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    view(&st, id).await
}

async fn open(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<Uuid>>, ApiError> {
    Ok(Json(
        srv::open_nodes(&st.pool)
            .await
            .map_err(db)?
            .into_iter()
            .collect(),
    ))
}
