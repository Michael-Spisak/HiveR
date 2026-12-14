//! Background upkeep: retention purge and failing OS runs that are stuck.

use std::time::Duration;

use hiver_core::os::RunState;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    audit::{self, ActorType, Entry},
    blobs::BlobStore,
    osrun,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Purged {
    pub jobs: u64,
    pub blobs: u64,
    pub outbox: u64,
}

/// Plan section 4: DONE/CANCELED jobs after 30 days, DEAD after 90, expired blobs (file and row),
/// sent webhook rows after 7 days. Audit rows are never touched here.
pub async fn purge(pool: &PgPool, blobs: &BlobStore) -> Result<Purged, sqlx::Error> {
    let mut out = Purged::default();
    // A blob an unfinished job reads or writes is kept, even if its timer ran out.
    // The row goes first, under the same test, and the file only if the row went: a job that
    // took the blob in between keeps both.
    loop {
        let due: Vec<(Uuid,)> = sqlx::query_as(
            "SELECT b.id FROM blobs b WHERE b.expires_at < now() \
             AND NOT EXISTS (SELECT 1 FROM job_inputs i JOIN jobs j ON j.id = i.job_id \
                             WHERE i.blob_id = b.id AND j.state IN ('PENDING','RUNNING','RETRYING')) \
             AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.id = b.job_id \
                             AND j.state IN ('PENDING','RUNNING','RETRYING')) \
             LIMIT 500",
        )
        .fetch_all(pool)
        .await?;
        let mut gone = 0;
        for (id,) in &due {
            let rel: Option<(String,)> = sqlx::query_as(
                "DELETE FROM blobs b WHERE b.id = $1 AND b.expires_at < now() \
                 AND NOT EXISTS (SELECT 1 FROM job_inputs i JOIN jobs j ON j.id = i.job_id \
                                 WHERE i.blob_id = b.id AND j.state IN ('PENDING','RUNNING','RETRYING')) \
                 AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.id = b.job_id \
                                 AND j.state IN ('PENDING','RUNNING','RETRYING')) \
                 RETURNING b.rel_path",
            )
            .bind(id)
            .fetch_optional(pool)
            .await?;
            if let Some((rel,)) = rel {
                blobs.remove(&rel).await;
                gone += 1;
            }
        }
        out.blobs += gone;
        if gone == 0 {
            break;
        }
    }
    out.jobs = sqlx::query(
        "DELETE FROM jobs WHERE \
         (state IN ('DONE','CANCELED') AND COALESCE(finished_at, updated_at) < now() - interval '30 days') \
         OR (state = 'DEAD' AND COALESCE(finished_at, updated_at) < now() - interval '90 days')",
    )
    .execute(pool)
    .await?
    .rows_affected();
    sqlx::query("DELETE FROM admin_sessions WHERE expires_at < now()")
        .execute(pool)
        .await?;
    out.outbox = sqlx::query(
        "DELETE FROM webhook_outbox WHERE state = 'sent' AND sent_at < now() - interval '7 days'",
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(out)
}

/// How long a run may stay in a state before the server gives up on it.
fn limit(s: &str) -> Option<Duration> {
    let h = |n: u64| Some(Duration::from_secs(n * 3600));
    match s {
        "CHECKING" => h(1),
        "AWAITING_APPROVAL" => h(24),
        "APPROVED" | "DRAINING" => h(6),
        "INSTALLING" => h(2),
        "REBOOT_REQUIRED" => h(24),
        "REBOOTING" => Some(Duration::from_secs(30 * 60)),
        _ => None,
    }
}

/// Fail runs stuck longer than their limit, free the node and the fleet-wide update slot.
pub async fn expire_stuck_runs(pool: &PgPool) -> Result<u64, osrun::RunError> {
    let rows: Vec<(Uuid, Uuid, String, i64)> = sqlx::query_as(
        "SELECT id, node_id, state, EXTRACT(EPOCH FROM now() - state_since)::bigint \
         FROM os_update_runs WHERE state NOT IN ('DONE','FAILED')",
    )
    .fetch_all(pool)
    .await?;
    let mut n = 0;
    for (run, node, state, age) in rows {
        let Some(max) = limit(&state) else { continue };
        if u64::try_from(age).unwrap_or(0) <= max.as_secs() {
            continue;
        }
        let mut tx = pool.begin().await?;
        // Look again under the lock: an admin may have moved the run since the select.
        let still: Option<(bool,)> = sqlx::query_as(
            "SELECT state_since < now() - make_interval(secs => $3) FROM os_update_runs \
             WHERE id = $1 AND state = $2 FOR UPDATE",
        )
        .bind(run)
        .bind(&state)
        .bind(max.as_secs() as f64)
        .fetch_optional(&mut *tx)
        .await?;
        if still != Some((true,)) {
            continue;
        }
        match osrun::transition(&mut tx, run, RunState::Failed).await {
            Ok(_) | Err(osrun::RunError::WrongState(_) | osrun::RunError::NotFound) => {}
            Err(e) => return Err(e),
        }
        sqlx::query("UPDATE os_update_runs SET log_tail = $2 WHERE id = $1")
            .bind(run)
            .bind(format!("timed out in {state} after {age} s"))
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE node_commands SET state = 'expired' WHERE run_id = $1 AND state IN ('queued','sent')")
            .bind(run)
            .execute(&mut *tx)
            .await?;
        osrun::set_draining(&mut tx, node, false).await?;
        audit::record(
            &mut tx,
            Entry {
                actor: ActorType::System,
                actor_id: "maintenance",
                action: "os.run.timeout",
                target: Some(("node", &node.to_string())),
                details: json!({ "run": run, "state": state, "age_secs": age }),
            },
        )
        .await?;
        tx.commit().await?;
        n += 1;
    }
    Ok(n)
}
