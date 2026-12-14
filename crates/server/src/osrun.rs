//! OS update runs and the command channel. Every state change goes through `RunState::can_go`.

use hiver_core::{
    api::cmd::{CheckResult, Command, InstallResult},
    os::RunState,
};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::audit::{self, ActorType, Entry};

type Tx<'a> = Transaction<'a, Postgres>;

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("run is {0}, not what this step needs")]
    WrongState(&'static str),
    #[error("unknown run")]
    NotFound,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

pub fn parse_state(s: &str) -> RunState {
    use RunState::*;
    [
        Checking,
        AwaitingApproval,
        Approved,
        Draining,
        Installing,
        RebootRequired,
        Rebooting,
        Done,
        Failed,
    ]
    .into_iter()
    .find(|x| x.as_str() == s)
    .unwrap_or(Failed)
}

/// Lock the run row and move it. Refuses moves the state machine does not allow.
pub async fn transition(tx: &mut Tx<'_>, run: Uuid, to: RunState) -> Result<RunState, RunError> {
    let cur: Option<(String,)> =
        sqlx::query_as("SELECT state FROM os_update_runs WHERE id = $1 FOR UPDATE")
            .bind(run)
            .fetch_optional(&mut **tx)
            .await?;
    let from = parse_state(&cur.ok_or(RunError::NotFound)?.0);
    if !from.can_go(to) {
        return Err(RunError::WrongState(from.as_str()));
    }
    sqlx::query("UPDATE os_update_runs SET state = $2, state_since = now(), finished_at = CASE WHEN $3 THEN now() ELSE finished_at END WHERE id = $1")
        .bind(run)
        .bind(to.as_str())
        .bind(to.is_final())
        .execute(&mut **tx)
        .await?;
    Ok(from)
}

pub async fn set_draining(tx: &mut Tx<'_>, node: Uuid, on: bool) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE nodes SET draining = $2 WHERE id = $1")
        .bind(node)
        .bind(on)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn enqueue(
    tx: &mut Tx<'_>,
    node: Uuid,
    run: Option<Uuid>,
    kind: &str,
    payload: Value,
    by: &str,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar("INSERT INTO node_commands (node_id, run_id, kind, payload, created_by) VALUES ($1, $2, $3, $4, $5) RETURNING id")
        .bind(node)
        .bind(run)
        .bind(kind)
        .bind(payload)
        .bind(by)
        .fetch_one(&mut **tx)
        .await
}

async fn audit_sys(
    tx: &mut Tx<'_>,
    node: Uuid,
    action: &str,
    details: Value,
) -> Result<(), sqlx::Error> {
    audit::record(
        tx,
        Entry {
            actor: ActorType::Node,
            actor_id: &node.to_string(),
            action,
            target: Some(("node", &node.to_string())),
            details,
        },
    )
    .await
}

/// Commands the node has not acknowledged. Delivered again on every heartbeat until acked or expired.
pub async fn deliver(pool: &PgPool, node: Uuid) -> Result<Vec<Command>, sqlx::Error> {
    sqlx::query("UPDATE node_commands SET state = 'expired' WHERE node_id = $1 AND state IN ('queued','sent') AND expires_at < now()").bind(node).execute(pool).await?;
    let rows: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "UPDATE node_commands SET state = 'sent' WHERE node_id = $1 AND state IN ('queued','sent') RETURNING id, kind, payload",
    )
    .bind(node)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, kind, payload)| {
            let mut v = payload.as_object().cloned().unwrap_or_default();
            v.insert("id".into(), json!(id));
            v.insert("kind".into(), json!(kind));
            serde_json::from_value(Value::Object(v)).ok()
        })
        .collect())
}

/// After each heartbeat: a DRAINING run whose node has no work left starts installing.
pub async fn advance_drained(
    pool: &PgPool,
    node: Uuid,
    active_reported: usize,
) -> Result<(), RunError> {
    if active_reported > 0 {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let run: Option<(Uuid, Value)> = sqlx::query_as("SELECT id, approved_packages FROM os_update_runs WHERE node_id = $1 AND state = 'DRAINING' FOR UPDATE").bind(node).fetch_optional(&mut *tx).await?;
    let Some((run, pkgs)) = run else {
        return Ok(());
    };
    // The server's own view counts too: an agent that forgot a job must not get its host patched under it.
    let (running,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM jobs WHERE node_id = $1 AND state = 'RUNNING'")
            .bind(node)
            .fetch_one(&mut *tx)
            .await?;
    if running > 0 {
        return Ok(());
    }
    transition(&mut tx, run, RunState::Installing).await?;
    enqueue(
        &mut tx,
        node,
        Some(run),
        "os_install",
        json!({ "packages": pkgs }),
        "system",
    )
    .await?;
    audit_sys(&mut tx, node, "os.install.start", json!({ "run": run })).await?;
    tx.commit().await?;
    Ok(())
}

/// The agent registered again. If it was rebooting, the reboot is over.
pub async fn after_register(pool: &PgPool, node: Uuid) -> Result<(), RunError> {
    let mut tx = pool.begin().await?;
    let run: Option<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM os_update_runs WHERE node_id = $1 AND state = 'REBOOTING' FOR UPDATE",
    )
    .bind(node)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((run,)) = run else { return Ok(()) };
    transition(&mut tx, run, RunState::Done).await?;
    set_draining(&mut tx, node, false).await?;
    audit_sys(&mut tx, node, "os.reboot.done", json!({ "run": run })).await?;
    tx.commit().await?;
    Ok(())
}

/// Result of a command, from the node. Moves the run it belongs to.
pub async fn ack(
    pool: &PgPool,
    node: Uuid,
    cmd: Uuid,
    state: &str,
    result: Option<Value>,
) -> Result<bool, RunError> {
    let mut tx = pool.begin().await?;
    let row: Option<(Option<Uuid>, String, String)> = sqlx::query_as(
        "SELECT run_id, kind, state FROM node_commands WHERE id = $1 AND node_id = $2 FOR UPDATE",
    )
    .bind(cmd)
    .bind(node)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((run, kind, cur)) = row else {
        return Ok(false);
    };
    if !matches!(cur.as_str(), "queued" | "sent") {
        return Ok(false); // second ack of the same command: ignore
    }
    let ok = state == "acked";
    sqlx::query("UPDATE node_commands SET state = $2, result = $3 WHERE id = $1")
        .bind(cmd)
        .bind(if ok { "acked" } else { "failed" })
        .bind(&result)
        .execute(&mut *tx)
        .await?;
    if let Some(run) = run {
        apply(&mut tx, node, run, &kind, ok, result).await?;
    }
    audit_sys(
        &mut tx,
        node,
        "command.ack",
        json!({ "command": cmd, "kind": kind, "ok": ok }),
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

async fn apply(
    tx: &mut Tx<'_>,
    node: Uuid,
    run: Uuid,
    kind: &str,
    ok: bool,
    result: Option<Value>,
) -> Result<(), RunError> {
    let log = |r: &Option<Value>| {
        r.as_ref()
            .and_then(|v| v.get("log_tail"))
            .and_then(Value::as_str)
            .map(|s| {
                s.chars()
                    .rev()
                    .take(8192)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>()
            })
    };
    if !ok {
        // Any failed step ends the run and lets the node work again. Nothing half-done is retried by itself.
        if transition(tx, run, RunState::Failed).await.is_ok() {
            sqlx::query("UPDATE os_update_runs SET log_tail = $2 WHERE id = $1")
                .bind(run)
                .bind(log(&result))
                .execute(&mut **tx)
                .await?;
            set_draining(tx, node, false).await?;
        }
        return Ok(());
    }
    match kind {
        "os_check" => {
            let r: CheckResult = result
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let next = if r.packages.is_empty() {
                RunState::Done
            } else {
                RunState::AwaitingApproval
            };
            transition(tx, run, next).await?;
            sqlx::query(
                "UPDATE os_update_runs SET packages = $2, reboot_required = $3 WHERE id = $1",
            )
            .bind(run)
            .bind(serde_json::to_value(&r.packages).unwrap_or_default())
            .bind(r.reboot_required)
            .execute(&mut **tx)
            .await?;
        }
        "os_install" => {
            let log_tail = log(&result);
            let r: InstallResult = result
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let next = if r.reboot_required {
                RunState::RebootRequired
            } else {
                RunState::Done
            };
            transition(tx, run, next).await?;
            sqlx::query(
                "UPDATE os_update_runs SET reboot_required = $2, log_tail = $3 WHERE id = $1",
            )
            .bind(run)
            .bind(r.reboot_required)
            .bind(log_tail)
            .execute(&mut **tx)
            .await?;
            if next == RunState::Done {
                set_draining(tx, node, false).await?;
            } // else: stays drained until the reboot is done
        }
        _ => {} // `reboot`: the run stays REBOOTING until the node registers again
    }
    Ok(())
}
