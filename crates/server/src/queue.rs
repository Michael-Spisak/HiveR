//! Job queue on PostgreSQL: create, claim, complete, fail.
//!
//! Rules:
//! - All time comes from the database clock (`now()`), never from the app host.
//! - The state machine in `hiver-core` decides every state change after a claim.
//! - `complete` and `fail` accept a result only for a live lease. Late results get `LeaseLost`.
//! - SQL is parameterized. No string building from input.

use hiver_core::{
    backoff,
    job::{Event, FailKind, JobState, Outcome, Snapshot, TransitionError, transition},
};
use sqlx::{PgPool, Postgres, Transaction};

use crate::audit;
use time::OffsetDateTime;
use uuid::Uuid;

const MAX_ERROR_BYTES: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("unknown or disabled job type")]
    UnknownJobType,
    #[error("app not found or disabled")]
    AppUnavailable,
    #[error("idempotency key reused with a different request")]
    IdempotencyConflict,
    #[error("queue full")]
    QueueFull,
    #[error("daily job cap reached")]
    DailyCap,
    #[error("lease lost")]
    LeaseLost,
    #[error("job not found")]
    NotFound,
    #[error("job is not finished")]
    NotFinished,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error(transparent)]
    Transition(#[from] TransitionError),
    #[error("corrupt state in database: {0}")]
    CorruptState(String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Job {
    pub id: Uuid,
    pub app_id: Uuid,
    pub job_type: String,
    pub params: serde_json::Value,
    pub state: String,
    pub priority: i16,
    pub attempt: i32,
    pub max_attempts: i32,
    pub run_at: OffsetDateTime,
    pub node_id: Option<Uuid>,
    pub lease_token: Option<Uuid>,
    pub lease_expires_at: Option<OffsetDateTime>,
    pub cancel_requested: bool,
    pub result: Option<serde_json::Value>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub created_at: OffsetDateTime,
    pub finished_at: Option<OffsetDateTime>,
}

impl Job {
    pub fn state(&self) -> Result<JobState, QueueError> {
        self.state
            .parse()
            .map_err(|_| QueueError::CorruptState(self.state.clone()))
    }
}

/// Column list for `Job`. A macro so it can join into `&'static str` SQL (sqlx 0.9 rejects dynamic SQL).
macro_rules! job_cols {
    () => {
        "id, app_id, job_type, params, state, priority, attempt, max_attempts, run_at, node_id, \
         lease_token, lease_expires_at, cancel_requested, result, error_code, error_message, \
         created_at, finished_at"
    };
}

// ---------------------------------------------------------------- create

#[derive(Debug)]
pub struct NewJob {
    pub app_id: Uuid,
    pub job_type: String,
    pub params: serde_json::Value,
    pub idempotency_key: String,
    /// SHA-256 of the canonical request body. Detects key reuse with a different body.
    pub request_hash: Vec<u8>,
    pub priority: i16,
    /// Input blobs the job reads. Each must be an unused input blob of the same app.
    pub inputs: Vec<Uuid>,
}

#[derive(Debug)]
pub enum Created {
    New(Job),
    /// Same key and same body as an earlier request.
    Existing(Job),
}

pub async fn create_job(pool: &PgPool, n: NewJob) -> Result<Created, QueueError> {
    let mut tx = pool.begin().await?;

    // Locking the app row serializes creates per app. That makes the idempotency check
    // and the queue and daily caps race-free.
    let app: Option<(i32, i32, i32, bool)> = sqlx::query_as(
        "SELECT max_queued, max_jobs_per_day, max_attempts_cap, enabled \
         FROM apps WHERE id = $1 FOR UPDATE",
    )
    .bind(n.app_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (max_queued, max_per_day, attempts_cap, enabled) = app.ok_or(QueueError::AppUnavailable)?;
    if !enabled {
        return Err(QueueError::AppUnavailable);
    }

    let existing: Option<(Vec<u8>, Uuid)> = sqlx::query_as(
        "SELECT request_hash, id FROM jobs WHERE app_id = $1 AND idempotency_key = $2",
    )
    .bind(n.app_id)
    .bind(&n.idempotency_key)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((hash, id)) = existing {
        if hash != n.request_hash {
            return Err(QueueError::IdempotencyConflict);
        }
        let job = fetch_job(&mut tx, id).await?;
        return Ok(Created::Existing(job));
    }

    let jt: Option<(i32, bool)> =
        sqlx::query_as("SELECT max_attempts, enabled FROM job_types WHERE name = $1")
            .bind(&n.job_type)
            .fetch_optional(&mut *tx)
            .await?;
    let (type_attempts, type_enabled) = jt.ok_or(QueueError::UnknownJobType)?;
    if !type_enabled {
        return Err(QueueError::UnknownJobType);
    }

    let (queued,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM jobs WHERE app_id = $1 AND state IN ('PENDING','RETRYING')",
    )
    .bind(n.app_id)
    .fetch_one(&mut *tx)
    .await?;
    if queued >= i64::from(max_queued) {
        return Err(QueueError::QueueFull);
    }

    let (today,): (i64,) = sqlx::query_as(
        "SELECT COALESCE(SUM(created), 0)::bigint FROM job_counters \
         WHERE app_id = $1 AND day = current_date",
    )
    .bind(n.app_id)
    .fetch_one(&mut *tx)
    .await?;
    if today >= i64::from(max_per_day) {
        return Err(QueueError::DailyCap);
    }

    let job: Job = sqlx::query_as(concat!(
        "INSERT INTO jobs (app_id, job_type, params, idempotency_key, request_hash, priority, max_attempts) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING ",
        job_cols!()
    ))
    .bind(n.app_id)
    .bind(&n.job_type)
    .bind(&n.params)
    .bind(&n.idempotency_key)
    .bind(&n.request_hash)
    .bind(n.priority)
    .bind(type_attempts.min(attempts_cap))
    .fetch_one(&mut *tx)
    .await?;

    if !n.inputs.is_empty() {
        // Only this app's own, still-unused input blobs may be attached (OWASP API1).
        let (ok,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM blobs b WHERE b.id = ANY($1) AND b.app_id = $2 AND b.kind = 'input' \
               AND b.expires_at > now() AND NOT EXISTS (SELECT 1 FROM job_inputs i WHERE i.blob_id = b.id)",
        )
        .bind(&n.inputs)
        .bind(n.app_id)
        .fetch_one(&mut *tx)
        .await?;
        let distinct = n
            .inputs
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len();
        if usize::try_from(ok).unwrap_or(0) != n.inputs.len() || distinct != n.inputs.len() {
            return Err(QueueError::InvalidInput("unknown blob".into()));
        }
        sqlx::query("INSERT INTO job_inputs (job_id, blob_id) SELECT $1, unnest($2::uuid[])")
            .bind(job.id)
            .bind(&n.inputs)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE blobs SET expires_at = now() + interval '7 days' WHERE id = ANY($1)")
            .bind(&n.inputs)
            .execute(&mut *tx)
            .await?;
    }

    bump_counters(
        &mut tx,
        n.app_id,
        &n.job_type,
        Counts {
            created: 1,
            ..Counts::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Created::New(job))
}

async fn fetch_job(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Job, QueueError> {
    Ok(
        sqlx::query_as(concat!("SELECT ", job_cols!(), " FROM jobs WHERE id = $1"))
            .bind(id)
            .fetch_one(&mut **tx)
            .await?,
    )
}

// ---------------------------------------------------------------- claim

#[derive(Debug)]
pub struct ClaimRequest {
    pub node_id: Uuid,
    pub job_types: Vec<String>,
    pub free_slots: i32,
    pub lease_secs: i32,
}

/// Claim jobs for a node.
///
/// Per type, in name order: lock the `job_types` row, count running jobs, then pick candidates
/// with `FOR UPDATE SKIP LOCKED`. The type lock makes `max_concurrency` exact. Name order
/// avoids deadlocks between claimers.
pub async fn claim(pool: &PgPool, req: ClaimRequest) -> Result<Vec<Job>, QueueError> {
    let mut types = req.job_types;
    types.sort();
    types.dedup();

    let mut tx = pool.begin().await?;
    let mut slots_left = req.free_slots;
    let mut claimed = Vec::new();

    for ty in types {
        if slots_left <= 0 {
            break;
        }
        let row: Option<(i32, Option<i32>, bool)> = sqlx::query_as(
            "SELECT slots, max_concurrency, enabled FROM job_types WHERE name = $1 FOR UPDATE",
        )
        .bind(&ty)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((type_slots, max_conc, true)) = row else {
            continue;
        };

        let mut n = slots_left / type_slots;
        if let Some(max) = max_conc {
            let (running,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM jobs WHERE job_type = $1 AND state = 'RUNNING'",
            )
            .bind(&ty)
            .fetch_one(&mut *tx)
            .await?;
            n = n.min(max.saturating_sub(i32::try_from(running).unwrap_or(i32::MAX)));
        }
        if n <= 0 {
            continue;
        }

        let jobs: Vec<Job> = sqlx::query_as(
            "WITH picked AS ( \
               SELECT id FROM jobs \
               WHERE job_type = $1 AND state IN ('PENDING','RETRYING') \
                 AND run_at <= now() AND NOT cancel_requested AND attempt < max_attempts \
               ORDER BY priority DESC, run_at \
               FOR UPDATE SKIP LOCKED \
               LIMIT $2) \
             UPDATE jobs j SET \
               state = 'RUNNING', attempt = j.attempt + 1, node_id = $3, \
               lease_token = gen_random_uuid(), \
               lease_expires_at = now() + make_interval(secs => $4), \
               started_at = now(), updated_at = now() \
             FROM picked WHERE j.id = picked.id \
             RETURNING j.*",
        )
        .bind(&ty)
        .bind(i64::from(n))
        .bind(req.node_id)
        .bind(f64::from(req.lease_secs))
        .fetch_all(&mut *tx)
        .await?;

        for j in &jobs {
            sqlx::query(
                "INSERT INTO job_attempts (job_id, attempt_no, node_id, lease_token) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(j.id)
            .bind(j.attempt)
            .bind(req.node_id)
            .bind(j.lease_token)
            .execute(&mut *tx)
            .await?;
        }
        slots_left -= type_slots * i32::try_from(jobs.len()).unwrap_or(i32::MAX);
        claimed.extend(jobs);
    }

    tx.commit().await?;
    Ok(claimed)
}

// ---------------------------------------------------------------- complete / fail

struct Leased {
    state: String,
    attempt: i32,
    max_attempts: i32,
    app_id: Uuid,
    job_type: String,
    backoff_base: i32,
    backoff_cap: i32,
}

/// Lock the job only if the lease is valid: right token, still RUNNING, not expired.
async fn lock_leased(
    tx: &mut Transaction<'_, Postgres>,
    job_id: Uuid,
    lease_token: Uuid,
) -> Result<Leased, QueueError> {
    let row: Option<(String, i32, i32, Uuid, String, i32, i32)> = sqlx::query_as(
        "SELECT j.state, j.attempt, j.max_attempts, j.app_id, j.job_type, \
                t.backoff_base_secs, t.backoff_cap_secs \
         FROM jobs j JOIN job_types t ON t.name = j.job_type \
         WHERE j.id = $1 AND j.state = 'RUNNING' AND j.lease_token = $2 \
           AND j.lease_expires_at > now() \
         FOR UPDATE OF j",
    )
    .bind(job_id)
    .bind(lease_token)
    .fetch_optional(&mut **tx)
    .await?;
    let (state, attempt, max_attempts, app_id, job_type, backoff_base, backoff_cap) =
        row.ok_or(QueueError::LeaseLost)?;
    Ok(Leased {
        state,
        attempt,
        max_attempts,
        app_id,
        job_type,
        backoff_base,
        backoff_cap,
    })
}

fn snapshot(l: &Leased) -> Result<Snapshot, QueueError> {
    Ok(Snapshot {
        state: l
            .state
            .parse()
            .map_err(|_| QueueError::CorruptState(l.state.clone()))?,
        attempt: l.attempt,
        max_attempts: l.max_attempts,
    })
}

pub async fn complete(
    pool: &PgPool,
    job_id: Uuid,
    lease_token: Uuid,
    result: Option<serde_json::Value>,
) -> Result<(), QueueError> {
    let mut tx = pool.begin().await?;
    let l = lock_leased(&mut tx, job_id, lease_token).await?;
    let out = transition(snapshot(&l)?, Event::Complete)?;

    sqlx::query(
        "UPDATE jobs SET state = $2, attempt = $3, result = $4, \
           lease_token = NULL, lease_expires_at = NULL, run_at = now(), \
           finished_at = now(), updated_at = now() \
         WHERE id = $1",
    )
    .bind(job_id)
    .bind(out.state.as_str())
    .bind(out.attempt)
    .bind(result)
    .execute(&mut *tx)
    .await?;
    end_attempt(&mut tx, lease_token, "done", None, None).await?;
    enqueue_webhook(&mut tx, job_id, l.app_id, "job.done").await?;
    bump_counters(
        &mut tx,
        l.app_id,
        &l.job_type,
        Counts {
            done: 1,
            ..Counts::default()
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug)]
pub struct FailReport {
    pub kind: FailKind,
    pub retryable: bool,
    pub exit_code: Option<i32>,
    pub message: String,
}

/// Report a failed attempt. Returns the job's new state.
pub async fn fail(
    pool: &PgPool,
    job_id: Uuid,
    lease_token: Uuid,
    report: FailReport,
) -> Result<JobState, QueueError> {
    let mut tx = pool.begin().await?;
    let l = lock_leased(&mut tx, job_id, lease_token).await?;
    let out = transition(
        snapshot(&l)?,
        Event::Fail {
            kind: report.kind,
            retryable: report.retryable,
        },
    )?;
    let message = truncate(&report.message, MAX_ERROR_BYTES);
    let delay = if out.backoff {
        backoff::delay_secs_random(
            u32::try_from(l.attempt).unwrap_or(1),
            u32::try_from(l.backoff_base).unwrap_or(10),
            u32::try_from(l.backoff_cap).unwrap_or(3600),
        )
    } else {
        0.0
    };

    end_attempt(
        &mut tx,
        lease_token,
        report.kind.attempt_outcome(),
        report.exit_code,
        Some(&message),
    )
    .await?;
    apply_outcome(
        &mut tx,
        job_id,
        &out,
        (l.app_id, &l.job_type),
        (report.kind.as_str(), &message),
        delay,
        i64::from(report.kind.counts_as_failure()),
    )
    .await?;
    tx.commit().await?;
    Ok(out.state)
}

async fn end_attempt(
    tx: &mut Transaction<'_, Postgres>,
    lease_token: Uuid,
    outcome: &str,
    exit_code: Option<i32>,
    error: Option<&str>,
) -> Result<(), QueueError> {
    sqlx::query(
        "UPDATE job_attempts SET ended_at = now(), outcome = $2, exit_code = $3, error = $4 \
         WHERE lease_token = $1",
    )
    .bind(lease_token)
    .bind(outcome)
    .bind(exit_code)
    .bind(error)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Write a transition result: job row, dead letter, counters. Lease is released.
async fn apply_outcome(
    tx: &mut Transaction<'_, Postgres>,
    job_id: Uuid,
    out: &Outcome,
    (app_id, job_type): (Uuid, &str),
    (error_code, message): (&str, &str),
    delay_secs: f64,
    failed: i64,
) -> Result<(), QueueError> {
    sqlx::query(
        "UPDATE jobs SET state = $2, attempt = $3, \
           run_at = now() + make_interval(secs => $4), \
           lease_token = NULL, lease_expires_at = NULL, \
           error_code = $5, error_message = $6, \
           finished_at = CASE WHEN $2 IN ('DEAD','CANCELED') THEN now() ELSE NULL END, \
           updated_at = now() \
         WHERE id = $1",
    )
    .bind(job_id)
    .bind(out.state.as_str())
    .bind(out.attempt)
    .bind(delay_secs)
    .bind(error_code)
    .bind(message)
    .execute(&mut **tx)
    .await?;

    if out.dead_letter {
        sqlx::query(
            "INSERT INTO dead_letters (job_id, last_error, error_history) VALUES ($1, $2, \
               (SELECT COALESCE(jsonb_agg(jsonb_build_object('attempt', attempt_no, \
                  'outcome', outcome, 'error', error, 'ended_at', ended_at) ORDER BY id), '[]'::jsonb) \
                FROM job_attempts WHERE job_id = $1)) \
             ON CONFLICT (job_id) DO UPDATE SET last_error = EXCLUDED.last_error, \
               error_history = EXCLUDED.error_history, died_at = now(), \
               replayed_at = NULL, replayed_by = NULL, discarded_at = NULL",
        )
        .bind(job_id)
        .bind(message)
        .execute(&mut **tx)
        .await?;
    }

    match out.state {
        JobState::Dead => enqueue_webhook(tx, job_id, app_id, "job.dead").await?,
        JobState::Canceled => enqueue_webhook(tx, job_id, app_id, "job.canceled").await?,
        _ => {}
    }

    bump_counters(
        tx,
        app_id,
        job_type,
        Counts {
            failed,
            dead: i64::from(out.dead_letter),
            ..Counts::default()
        },
    )
    .await
}

// ---------------------------------------------------------------- heartbeat

/// Extra time past `timeout_secs` before the server stops extending a lease. The agent's own
/// timer fires first, so a timeout is reported as a timeout and not as a lost lease.
const DEADLINE_GRACE_SECS: i32 = 15;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct HeartbeatResult {
    pub extended: Vec<Uuid>,
    pub lost: Vec<Uuid>,
    pub cancel: Vec<Uuid>,
}

/// Extend the leases a node lists. A lease is never extended past `started_at + timeout + grace`.
/// Anything not extended is reported as lost.
pub async fn heartbeat(
    pool: &PgPool,
    node_id: Uuid,
    active: &[(Uuid, Uuid)],
    lease_secs: i32,
) -> Result<HeartbeatResult, QueueError> {
    let ids: Vec<Uuid> = active.iter().map(|a| a.0).collect();
    let tokens: Vec<Uuid> = active.iter().map(|a| a.1).collect();

    let rows: Vec<(Uuid, bool)> = sqlx::query_as(
        "UPDATE jobs j SET \
           lease_expires_at = LEAST(now() + make_interval(secs => $4), \
                                    j.started_at + make_interval(secs => t.timeout_secs + $5)), \
           updated_at = now() \
         FROM job_types t, unnest($1::uuid[], $2::uuid[]) AS a(id, token) \
         WHERE t.name = j.job_type AND j.id = a.id AND j.lease_token = a.token \
           AND j.node_id = $3 AND j.state = 'RUNNING' AND j.lease_expires_at > now() \
           AND j.started_at + make_interval(secs => t.timeout_secs + $5) > now() \
         RETURNING j.id, j.cancel_requested",
    )
    .bind(&ids)
    .bind(&tokens)
    .bind(node_id)
    .bind(f64::from(lease_secs))
    .bind(DEADLINE_GRACE_SECS)
    .fetch_all(pool)
    .await?;

    sqlx::query("UPDATE nodes SET last_seen_at = now(), active_jobs = $2 WHERE id = $1")
        .bind(node_id)
        .bind(i32::try_from(active.len()).unwrap_or(i32::MAX))
        .execute(pool)
        .await?;

    let extended: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
    let cancel = rows.iter().filter(|r| r.1).map(|r| r.0).collect();
    let lost = ids
        .into_iter()
        .filter(|id| !extended.contains(id))
        .collect();
    Ok(HeartbeatResult {
        extended,
        lost,
        cancel,
    })
}

/// Store host load from a heartbeat. Values are clamped: the agent is not trusted (OWASP API10).
pub async fn record_metrics(
    pool: &PgPool,
    node_id: Uuid,
    m: &hiver_core::api::agent::NodeMetrics,
) -> Result<(), QueueError> {
    let cpu = if m.cpu_pct.is_finite() {
        m.cpu_pct.clamp(0.0, 100.0)
    } else {
        0.0
    };
    sqlx::query(
        "UPDATE nodes SET cpu_pct = $2, ram_total_mb = $3, ram_free_mb = $4, disk_free_mb = $5 WHERE id = $1",
    )
    .bind(node_id)
    .bind(cpu)
    .bind(m.ram_total_mb.max(0))
    .bind(m.ram_free_mb.max(0))
    .bind(m.disk_free_mb.max(0))
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- reaper

/// Requeue (or kill) jobs whose lease ran out. Returns how many were handled.
/// Safe to run from several servers: rows are taken with `SKIP LOCKED`.
pub async fn reap_expired(pool: &PgPool, limit: i64) -> Result<usize, QueueError> {
    let mut tx = pool.begin().await?;
    #[derive(sqlx::FromRow)]
    struct Expired {
        id: Uuid,
        state: String,
        attempt: i32,
        max_attempts: i32,
        app_id: Uuid,
        job_type: String,
        lease_token: Option<Uuid>,
    }
    let rows: Vec<Expired> = sqlx::query_as(
        "SELECT id, state, attempt, max_attempts, app_id, job_type, lease_token FROM jobs \
         WHERE state = 'RUNNING' AND lease_expires_at < now() \
         ORDER BY lease_expires_at LIMIT $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;

    for e in &rows {
        let snap = Snapshot {
            state: e
                .state
                .parse()
                .map_err(|_| QueueError::CorruptState(e.state.clone()))?,
            attempt: e.attempt,
            max_attempts: e.max_attempts,
        };
        let out = transition(snap, Event::LeaseExpired)?;
        if let Some(token) = e.lease_token {
            end_attempt(&mut tx, token, "lease_expired", None, Some("lease expired")).await?;
        }
        apply_outcome(
            &mut tx,
            e.id,
            &out,
            (e.app_id, &e.job_type),
            (
                "lease_expired",
                "lease expired: no heartbeat from the agent",
            ),
            0.0,
            1,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(rows.len())
}

// ---------------------------------------------------------------- webhooks

/// Queue a webhook for the app, if it has a URL. Runs in the caller's transaction, so the
/// event exists if and only if the state change committed.
async fn enqueue_webhook(
    tx: &mut Transaction<'_, Postgres>,
    job_id: Uuid,
    app_id: Uuid,
    event: &str,
) -> Result<(), QueueError> {
    sqlx::query(
        "INSERT INTO webhook_outbox (job_id, app_id, event) \
         SELECT $1, id, $3 FROM apps WHERE id = $2 AND webhook_url IS NOT NULL",
    )
    .bind(job_id)
    .bind(app_id)
    .bind(event)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------- cancel

/// Cancel a job for its owner. Not found and "someone else's" look the same (OWASP API1).
/// PENDING/RETRYING jobs end at once. A RUNNING job is flagged and the agent kills it at its
/// next heartbeat. Cancelling a CANCELED job is a no-op.
pub async fn cancel_job(pool: &PgPool, app_id: Uuid, job_id: Uuid) -> Result<JobState, QueueError> {
    let mut tx = pool.begin().await?;
    let row: Option<(String, i32, i32, String)> = sqlx::query_as(
        "SELECT state, attempt, max_attempts, job_type FROM jobs \
         WHERE id = $1 AND app_id = $2 FOR UPDATE",
    )
    .bind(job_id)
    .bind(app_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (state, attempt, max_attempts, job_type) = row.ok_or(QueueError::NotFound)?;
    let state: JobState = state
        .parse()
        .map_err(|_| QueueError::CorruptState(state.clone()))?;
    if state == JobState::Canceled {
        return Ok(state);
    }
    let out = transition(
        Snapshot {
            state,
            attempt,
            max_attempts,
        },
        Event::Cancel,
    )?;

    if out.cancel_requested {
        sqlx::query("UPDATE jobs SET cancel_requested = true, updated_at = now() WHERE id = $1")
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
    } else {
        apply_outcome(
            &mut tx,
            job_id,
            &out,
            (app_id, &job_type),
            ("canceled", "canceled by app"),
            0.0,
            0,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(out.state)
}

// ---------------------------------------------------------------- dead-letter queue

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeadLetter {
    pub job_id: Uuid,
    pub app_id: Uuid,
    pub job_type: String,
    pub attempt: i32,
    pub died_at: OffsetDateTime,
    pub last_error: String,
    pub error_history: serde_json::Value,
    pub replayed_at: Option<OffsetDateTime>,
    pub discarded_at: Option<OffsetDateTime>,
}

/// Dead jobs that were neither replayed nor discarded, newest first.
pub async fn list_dead(pool: &PgPool, limit: i64) -> Result<Vec<DeadLetter>, QueueError> {
    Ok(sqlx::query_as(
        "SELECT d.job_id, j.app_id, j.job_type, j.attempt, d.died_at, d.last_error, d.error_history, \
                d.replayed_at, d.discarded_at \
         FROM dead_letters d JOIN jobs j ON j.id = d.job_id \
         WHERE j.state = 'DEAD' AND d.discarded_at IS NULL \
         ORDER BY d.died_at DESC LIMIT $1",
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await?)
}

/// Admin: put a dead job back in the queue with a fresh attempt counter. The job keeps its ID.
pub async fn replay_dead(pool: &PgPool, job_id: Uuid, admin: &str) -> Result<(), QueueError> {
    let mut tx = pool.begin().await?;
    let (state, attempt, max_attempts): (String, i32, i32) =
        sqlx::query_as("SELECT state, attempt, max_attempts FROM jobs WHERE id = $1 FOR UPDATE")
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(QueueError::NotFound)?;
    let state: JobState = state
        .parse()
        .map_err(|_| QueueError::CorruptState(state.clone()))?;
    let out = transition(
        Snapshot {
            state,
            attempt,
            max_attempts,
        },
        Event::Replay,
    )?;

    sqlx::query(
        "UPDATE jobs SET state = $2, attempt = $3, run_at = now(), cancel_requested = false, \
           error_code = NULL, error_message = NULL, finished_at = NULL, updated_at = now() \
         WHERE id = $1",
    )
    .bind(job_id)
    .bind(out.state.as_str())
    .bind(out.attempt)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE dead_letters SET replayed_at = now(), replayed_by = $2 WHERE job_id = $1")
        .bind(job_id)
        .bind(admin)
        .execute(&mut *tx)
        .await?;
    audit::record(
        &mut tx,
        audit::Entry {
            actor: audit::ActorType::Admin,
            actor_id: admin,
            action: "dlq.replay",
            target: Some(("job", &job_id.to_string())),
            details: serde_json::json!({ "attempts_before": attempt }),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Admin: hide a dead job from the DLQ list. The job stays DEAD.
pub async fn discard_dead(pool: &PgPool, job_id: Uuid, admin: &str) -> Result<(), QueueError> {
    let mut tx = pool.begin().await?;
    let done = sqlx::query(
        "UPDATE dead_letters SET discarded_at = now() \
         WHERE job_id = $1 AND discarded_at IS NULL \
           AND EXISTS (SELECT 1 FROM jobs WHERE id = $1 AND state = 'DEAD')",
    )
    .bind(job_id)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Err(QueueError::NotFound);
    }
    audit::record(
        &mut tx,
        audit::Entry {
            actor: audit::ActorType::Admin,
            actor_id: admin,
            action: "dlq.discard",
            target: Some(("job", &job_id.to_string())),
            details: serde_json::json!({}),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------- reads

#[derive(Debug, Default)]
pub struct JobFilter {
    pub app_id: Option<Uuid>,
    pub state: Option<String>,
    pub job_type: Option<String>,
    /// Keyset cursor: continue after this `(created_at, id)`.
    pub before: Option<(OffsetDateTime, Uuid)>,
    pub limit: i64,
}

/// Newest first. With `app_id` set, an app sees only its own jobs.
pub async fn list_jobs(pool: &PgPool, f: &JobFilter) -> Result<Vec<Job>, QueueError> {
    Ok(sqlx::query_as(concat!(
        "SELECT ",
        job_cols!(),
        " FROM jobs WHERE ($1::uuid IS NULL OR app_id = $1) AND ($2::text IS NULL OR state = $2) \
           AND ($3::text IS NULL OR job_type = $3) \
           AND ($4::timestamptz IS NULL OR (created_at, id) < ($4, $5)) \
         ORDER BY created_at DESC, id DESC LIMIT $6"
    ))
    .bind(f.app_id)
    .bind(&f.state)
    .bind(&f.job_type)
    .bind(f.before.map(|b| b.0))
    .bind(f.before.map(|b| b.1))
    .bind(f.limit.clamp(1, 100))
    .fetch_all(pool)
    .await?)
}

/// One job. `app_id = Some` restricts to the owner: someone else's job looks like a missing one.
pub async fn get_job(
    pool: &PgPool,
    id: Uuid,
    app_id: Option<Uuid>,
) -> Result<Option<Job>, QueueError> {
    Ok(sqlx::query_as(concat!(
        "SELECT ",
        job_cols!(),
        " FROM jobs WHERE id = $1 AND ($2::uuid IS NULL OR app_id = $2)"
    ))
    .bind(id)
    .bind(app_id)
    .fetch_optional(pool)
    .await?)
}

/// Remove a finished job with its input and output blobs. Returns the files to delete.
pub async fn purge_job(pool: &PgPool, app_id: Uuid, id: Uuid) -> Result<Vec<String>, QueueError> {
    let mut tx = pool.begin().await?;
    let (state,): (String,) =
        sqlx::query_as("SELECT state FROM jobs WHERE id = $1 AND app_id = $2 FOR UPDATE")
            .bind(id)
            .bind(app_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(QueueError::NotFound)?;
    if !matches!(state.as_str(), "DONE" | "DEAD" | "CANCELED") {
        return Err(QueueError::NotFinished);
    }
    let files: Vec<(String,)> = sqlx::query_as(
        "DELETE FROM blobs b WHERE b.job_id = $1 \
           OR (EXISTS (SELECT 1 FROM job_inputs i WHERE i.blob_id = b.id AND i.job_id = $1) \
               AND NOT EXISTS (SELECT 1 FROM job_inputs i WHERE i.blob_id = b.id AND i.job_id <> $1)) \
         RETURNING b.rel_path",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(files.into_iter().map(|f| f.0).collect())
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OutputBlob {
    pub job_id: Uuid,
    pub id: Uuid,
    pub size_bytes: i64,
    pub sha256: Vec<u8>,
    pub name: Option<String>,
}

pub async fn output_blobs(pool: &PgPool, job_ids: &[Uuid]) -> Result<Vec<OutputBlob>, QueueError> {
    Ok(sqlx::query_as(
        "SELECT job_id, id, size_bytes, sha256, name FROM blobs \
         WHERE job_id = ANY($1) AND kind = 'output' AND expires_at > now() ORDER BY created_at",
    )
    .bind(job_ids)
    .fetch_all(pool)
    .await?)
}

/// Is `lease_token` the live lease for `job_id`, held by `node_id`? Returns the owning app and job type.
pub async fn lease_holder(
    pool: &PgPool,
    job_id: Uuid,
    lease_token: Uuid,
    node_id: Uuid,
) -> Result<Option<(Uuid, String)>, QueueError> {
    Ok(sqlx::query_as(
        "SELECT app_id, job_type FROM jobs \
         WHERE id = $1 AND lease_token = $2 AND node_id = $3 AND state = 'RUNNING' AND lease_expires_at > now()",
    )
    .bind(job_id)
    .bind(lease_token)
    .bind(node_id)
    .fetch_optional(pool)
    .await?)
}

// ---------------------------------------------------------------- nodes

/// Record what a node reports at startup. Returns the job types that exist in the registry.
pub async fn register_node(
    pool: &PgPool,
    node_id: Uuid,
    agent_version: &str,
    os: &str,
    arch: &str,
    cpu_cores: Option<i32>,
    job_types: &[String],
) -> Result<Vec<String>, QueueError> {
    let known: Vec<String> = job_types
        .iter()
        .filter(|t| hiver_core::job::types::registry().get(t).is_some())
        .cloned()
        .collect();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE nodes SET agent_version = $2, os = $3, arch = $4, cpu_cores = $5, last_seen_at = now() WHERE id = $1",
    )
    .bind(node_id)
    .bind(agent_version)
    .bind(os)
    .bind(arch)
    .bind(cpu_cores)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM node_job_types WHERE node_id = $1")
        .bind(node_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO node_job_types (node_id, job_type) SELECT $1, unnest($2::text[])")
        .bind(node_id)
        .bind(&known)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(known)
}

/// The subset of `wanted` this node registered for.
pub async fn node_supports(
    pool: &PgPool,
    node_id: Uuid,
    wanted: &[String],
) -> Result<Vec<String>, QueueError> {
    Ok(sqlx::query_scalar(
        "SELECT job_type FROM node_job_types WHERE node_id = $1 AND job_type = ANY($2)",
    )
    .bind(node_id)
    .bind(wanted)
    .fetch_all(pool)
    .await?)
}

// ---------------------------------------------------------------- counters

#[derive(Default)]
struct Counts {
    created: i64,
    done: i64,
    failed: i64,
    dead: i64,
}

async fn bump_counters(
    tx: &mut Transaction<'_, Postgres>,
    app_id: Uuid,
    job_type: &str,
    c: Counts,
) -> Result<(), QueueError> {
    sqlx::query(
        "INSERT INTO job_counters (day, app_id, job_type, created, done, failed, dead) \
         VALUES (current_date, $1, $2, $3, $4, $5, $6) \
         ON CONFLICT (day, app_id, job_type) DO UPDATE SET \
           created = job_counters.created + EXCLUDED.created, \
           done    = job_counters.done    + EXCLUDED.done, \
           failed  = job_counters.failed  + EXCLUDED.failed, \
           dead    = job_counters.dead    + EXCLUDED.dead",
    )
    .bind(app_id)
    .bind(job_type)
    .bind(c.created)
    .bind(c.done)
    .bind(c.failed)
    .bind(c.dead)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Cut to at most `max` bytes on a char boundary.
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_respects_char_boundary() {
        assert_eq!(truncate("abc", 10), "abc");
        assert_eq!(truncate("héllo", 2), "h"); // 'é' is 2 bytes, cut at 2 would split it
        assert_eq!(truncate("aaaa", 2), "aa");
    }
}
