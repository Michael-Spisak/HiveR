//! Admin routes: OS update runs and signed agent releases.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    routing::{delete, get, post},
};
use hiver_core::{
    api::cmd::{Package, valid_package_name},
    os::RunState,
    release::Version,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::admin::{audit_tx, db};
use crate::{
    app::AppState,
    auth::AdminAuth,
    error::ApiError,
    extract::ApiJson,
    osrun::{self, RunError},
};

const MAX_RELEASE: usize = 64 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/nodes/{id}/os/check", post(start_check))
        .route("/nodes/{id}/update", post(queue_agent_update))
        .route("/os-runs", get(list_runs))
        .route("/os-runs/{id}", get(get_run))
        .route("/os-runs/{id}/approve", post(approve))
        .route("/os-runs/{id}/reboot", post(reboot))
        .route("/os-runs/{id}/cancel", post(cancel))
        .route(
            "/releases",
            post(upload_release)
                .get(list_releases)
                .layer(DefaultBodyLimit::max(MAX_RELEASE)),
        )
        .route("/releases/rotation", post(upload_rotation))
        .route("/releases/{version}", delete(delete_release))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RotationBody {
    new_key: String,
    signature: String,
}

/// Stored as given. Only agents can check it: the server never holds a release key.
async fn upload_rotation(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    crate::extract::ApiJson(b): crate::extract::ApiJson<RotationBody>,
) -> Result<StatusCode, ApiError> {
    let (Some(key), Some(sig)) = (
        hex::decode(&b.new_key).ok().filter(|k| k.len() == 32),
        hex::decode(&b.signature).ok().filter(|s| s.len() == 64),
    ) else {
        return Err(ApiError::bad_request(
            "new_key must be 64 hex characters, signature 128",
        ));
    };
    let mut tx = st.pool.begin().await.map_err(db)?;
    sqlx::query(
        "INSERT INTO release_rotations (new_key, signature, uploaded_by) VALUES ($1, $2, $3)",
    )
    .bind(&key)
    .bind(&sig)
    .bind(&a.email)
    .execute(&mut *tx)
    .await
    .map_err(db)?; // same key twice: 409
    audit_tx(
        &mut tx,
        &a.email,
        "release.rotation",
        ("release_key", &b.new_key),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::CREATED)
}

fn run_err(e: RunError) -> ApiError {
    match e {
        RunError::WrongState(s) => {
            ApiError::new(StatusCode::CONFLICT, "invalid_state", format!("run is {s}"))
        }
        RunError::NotFound => ApiError::not_found(),
        RunError::Db(e) => db(e),
    }
}

/// Only Linux nodes have an OS updater so far.
async fn linux_node(st: &AppState, id: Uuid) -> Result<(), ApiError> {
    let r: Option<(Option<String>,)> =
        sqlx::query_as("SELECT os FROM nodes WHERE id = $1 AND revoked_at IS NULL")
            .bind(id)
            .fetch_optional(&st.pool)
            .await
            .map_err(db)?;
    match r {
        None => Err(ApiError::not_found()),
        Some((Some(os),)) if os == "linux" || os == "windows" => Ok(()),
        Some(_) => Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported_os",
            "OS updates are implemented for Linux and Windows nodes only",
        )),
    }
}

async fn start_check(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    linux_node(&st, id).await?;
    let mut tx = st.pool.begin().await.map_err(db)?;
    let run: Uuid = sqlx::query_scalar("INSERT INTO os_update_runs (node_id, state, started_by) VALUES ($1, 'CHECKING', $2) RETURNING id").bind(id).bind(&a.email).fetch_one(&mut *tx).await.map_err(db)?;
    osrun::enqueue(&mut tx, id, Some(run), "os_check", json!({}), &a.email)
        .await
        .map_err(db)?;
    audit_tx(
        &mut tx,
        &a.email,
        "os.check",
        ("node", &id.to_string()),
        json!({ "run": run }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "run": run }))))
}

macro_rules! run_cols {
    () => {
        "id, node_id, state, packages, approved_packages, reboot_required, started_by, approved_by, log_tail, created_at::text AS created_at"
    };
}

#[derive(sqlx::FromRow, serde::Serialize)]
struct RunRow {
    id: Uuid,
    node_id: Uuid,
    state: String,
    packages: Value,
    approved_packages: Value,
    reboot_required: bool,
    started_by: String,
    approved_by: Option<String>,
    log_tail: Option<String>,
    created_at: String,
}

async fn list_runs(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<RunRow>>, ApiError> {
    Ok(Json(
        sqlx::query_as(concat!(
            "SELECT ",
            run_cols!(),
            " FROM os_update_runs ORDER BY created_at DESC LIMIT 100"
        ))
        .fetch_all(&st.pool)
        .await
        .map_err(db)?,
    ))
}

async fn get_run(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<Json<RunRow>, ApiError> {
    sqlx::query_as(concat!(
        "SELECT ",
        run_cols!(),
        " FROM os_update_runs WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&st.pool)
    .await
    .map_err(db)?
    .map(Json)
    .ok_or_else(ApiError::not_found)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approve {
    packages: Vec<String>,
}

/// Approve exactly these packages. The node drains first, then installs only this set.
async fn approve(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
    ApiJson(b): ApiJson<Approve>,
) -> Result<Json<Value>, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let row: Option<(Uuid, String, Value)> = sqlx::query_as(
        "SELECT node_id, state, packages FROM os_update_runs WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?;
    let (node, state, found) = row.ok_or_else(ApiError::not_found)?;
    if osrun::parse_state(&state) != RunState::AwaitingApproval {
        return Err(run_err(RunError::WrongState(
            osrun::parse_state(&state).as_str(),
        )));
    }
    let listed: Vec<Package> = serde_json::from_value(found).unwrap_or_default();
    let mut want = b.packages;
    want.sort();
    want.dedup();
    if want.is_empty()
        || want.len() > 500
        || want
            .iter()
            .any(|p| !valid_package_name(p) || !listed.iter().any(|l| &l.name == p))
    {
        return Err(ApiError::bad_request(
            "approve a non-empty subset of the packages the check found",
        ));
    }
    // APPROVED takes the fleet-wide slot; a second concurrent update fails here with 409.
    osrun::transition(&mut tx, id, RunState::Approved)
        .await
        .map_err(run_err)?;
    sqlx::query("UPDATE os_update_runs SET approved_packages = $2, approved_by = $3, approved_at = now() WHERE id = $1").bind(id).bind(json!(want)).bind(&a.email).execute(&mut *tx).await.map_err(db)?;
    osrun::transition(&mut tx, id, RunState::Draining)
        .await
        .map_err(run_err)?;
    osrun::set_draining(&mut tx, node, true).await.map_err(db)?;
    audit_tx(
        &mut tx,
        &a.email,
        "os.approve",
        ("node", &node.to_string()),
        json!({ "run": id, "packages": want }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(json!({ "run": id, "state": "DRAINING" })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reboot {
    /// Must be the node's name, typed by the admin.
    confirm: String,
}

async fn reboot(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
    ApiJson(b): ApiJson<Reboot>,
) -> Result<Json<Value>, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let row: Option<(Uuid, String, String)> =
        sqlx::query_as("SELECT r.node_id, r.state, n.name FROM os_update_runs r JOIN nodes n ON n.id = r.node_id WHERE r.id = $1 FOR UPDATE OF r").bind(id).fetch_optional(&mut *tx).await.map_err(db)?;
    let (node, state, name) = row.ok_or_else(ApiError::not_found)?;
    if osrun::parse_state(&state) != RunState::RebootRequired {
        return Err(run_err(RunError::WrongState(
            osrun::parse_state(&state).as_str(),
        )));
    }
    if b.confirm != name {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "confirm_mismatch",
            "type the node name to confirm the reboot",
        ));
    }
    // Reboot only on a drained machine: the server counts running jobs itself.
    let (running,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM jobs WHERE node_id = $1 AND state = 'RUNNING'")
            .bind(node)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
    if running > 0 {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "not_drained",
            "jobs are still running on this node",
        ));
    }
    osrun::transition(&mut tx, id, RunState::Rebooting)
        .await
        .map_err(run_err)?;
    osrun::enqueue(&mut tx, node, Some(id), "reboot", json!({}), &a.email)
        .await
        .map_err(db)?;
    audit_tx(
        &mut tx,
        &a.email,
        "os.reboot",
        ("node", &node.to_string()),
        json!({ "run": id }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(Json(json!({ "run": id, "state": "REBOOTING" })))
}

/// Stop a run that has not started changing the machine yet.
async fn cancel(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let row: Option<(Uuid, String)> =
        sqlx::query_as("SELECT node_id, state FROM os_update_runs WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    let (node, state) = row.ok_or_else(ApiError::not_found)?;
    let s = osrun::parse_state(&state);
    if !matches!(
        s,
        RunState::Checking
            | RunState::AwaitingApproval
            | RunState::Approved
            | RunState::Draining
            | RunState::RebootRequired
    ) {
        return Err(run_err(RunError::WrongState(s.as_str())));
    }
    osrun::transition(&mut tx, id, RunState::Failed)
        .await
        .map_err(run_err)?;
    sqlx::query("UPDATE node_commands SET state = 'expired' WHERE run_id = $1 AND state IN ('queued','sent')").bind(id).execute(&mut *tx).await.map_err(db)?;
    osrun::set_draining(&mut tx, node, false)
        .await
        .map_err(db)?;
    audit_tx(
        &mut tx,
        &a.email,
        "os.cancel",
        ("node", &node.to_string()),
        json!({ "run": id, "was": state }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::NO_CONTENT)
}

// ------------------------------------------------------------------ signed releases

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upload {
    version: String,
    os: String,
    arch: String,
    /// Hex Ed25519 signature made offline with `hiverctl release sign`.
    signature: String,
}

/// The server stores what it is given and computes the hash itself. It cannot check the signature
/// (the public key is in the agent only); an unsigned or wrongly signed file is refused by every agent.
async fn upload_release(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Query(q): Query<Upload>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let sig = hex::decode(&q.signature)
        .ok()
        .filter(|s| s.len() == 64)
        .ok_or_else(|| ApiError::bad_request("signature must be 128 hex characters"))?;
    if Version::parse(&q.version).is_none()
        || !matches!(q.os.as_str(), "linux" | "windows" | "macos")
        || q.arch.is_empty()
        || q.arch.len() > 16
        || !q
            .arch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(ApiError::bad_request("bad version, os or arch"));
    }
    if body.len() < 1024 {
        return Err(ApiError::bad_request("file is too small to be an agent"));
    }
    let sha = Sha256::digest(&body).to_vec();
    let mut tx = st.pool.begin().await.map_err(db)?;
    sqlx::query("INSERT INTO agent_releases (version, os, arch, sha256, signature, file, uploaded_by) VALUES ($1, $2, $3, $4, $5, $6, $7)")
        .bind(&q.version)
        .bind(&q.os)
        .bind(&q.arch)
        .bind(&sha)
        .bind(&sig)
        .bind(body.as_ref())
        .bind(&a.email)
        .execute(&mut *tx)
        .await
        .map_err(db)?; // same version twice: 409
    audit_tx(
        &mut tx,
        &a.email,
        "release.upload",
        ("release", &format!("{}/{}/{}", q.version, q.os, q.arch)),
        json!({ "sha256": hex::encode(&sha), "bytes": body.len() }),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::CREATED)
}

async fn list_releases(
    State(st): State<AppState>,
    AdminAuth(_): AdminAuth,
) -> Result<Json<Vec<Value>>, ApiError> {
    let rows: Vec<(String, String, String, Vec<u8>, String)> = sqlx::query_as("SELECT version, os, arch, sha256, created_at::text FROM agent_releases ORDER BY created_at DESC").fetch_all(&st.pool).await.map_err(db)?;
    Ok(Json(rows.into_iter().map(|(v, o, a, h, t)| json!({ "version": v, "os": o, "arch": a, "sha256": hex::encode(h), "created_at": t })).collect()))
}

/// Ask a node to update itself to the newest signed release. It checks the signature itself.
async fn queue_agent_update(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n: Option<(i32,)> =
        sqlx::query_as("SELECT 1 FROM nodes WHERE id = $1 AND revoked_at IS NULL")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db)?;
    n.ok_or_else(ApiError::not_found)?;
    osrun::enqueue(&mut tx, id, None, "agent_update", json!({}), &a.email)
        .await
        .map_err(db)?;
    audit_tx(
        &mut tx,
        &a.email,
        "agent.update",
        ("node", &id.to_string()),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    os: String,
    arch: String,
}

/// The server cannot tell a bad release from a good one (it holds no key), so an admin removes it.
/// Agents already running that version keep running. Nothing else changes.
async fn delete_release(
    State(st): State<AppState>,
    AdminAuth(a): AdminAuth,
    Path(version): Path<String>,
    Query(t): Query<Target>,
) -> Result<StatusCode, ApiError> {
    let mut tx = st.pool.begin().await.map_err(db)?;
    let n = sqlx::query("DELETE FROM agent_releases WHERE version = $1 AND os = $2 AND arch = $3")
        .bind(&version)
        .bind(&t.os)
        .bind(&t.arch)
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
        "release.delete",
        ("release", &format!("{version}/{}/{}", t.os, t.arch)),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(db)?;
    Ok(StatusCode::NO_CONTENT)
}
