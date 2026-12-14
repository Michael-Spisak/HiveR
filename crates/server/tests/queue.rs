//! Integration tests for the queue. Needs PostgreSQL: `just db-up`, `DATABASE_URL` set.

use std::collections::HashSet;

use hiver_core::job::{FailKind, JobState};
use hiver_server::queue::{
    Created, FailReport, QueueError, claim, complete, create_job, fail, heartbeat, reap_expired,
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

mod common;
use common::*;

// ---------------------------------------------------------------- claim

#[sqlx::test(migrations = "../../migrations")]
async fn claim_runs_job_and_takes_a_lease(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = make(&pool, a, "echo", "k1").await;

    let jobs = claim(&pool, claim_req(n, "echo", 2)).await.unwrap();
    assert_eq!(jobs.len(), 1);
    let j = &jobs[0];
    assert_eq!(j.id, id);
    assert_eq!(j.state().unwrap(), JobState::Running);
    assert_eq!(j.attempt, 1);
    assert_eq!(j.node_id, Some(n));
    assert!(j.lease_token.is_some() && j.lease_expires_at.is_some());

    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM job_attempts WHERE job_id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 1);

    assert!(
        claim(&pool, claim_req(n, "echo", 2))
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn claim_respects_free_slots_and_priority(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let low = make(&pool, a, "echo", "low").await;
    let mut hi = new_job(a, "echo", "hi");
    hi.priority = 9;
    let Created::New(hi) = create_job(&pool, hi).await.unwrap() else {
        panic!()
    };

    let got = claim(&pool, claim_req(n, "echo", 1)).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].id, hi.id);
    assert_eq!(state_of(&pool, low).await, "PENDING");
}

/// 8 claimers, 1000 jobs: every job is claimed exactly once.
#[sqlx::test(migrations = "../../migrations")]
async fn concurrent_claimers_never_double_claim(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    job_type(&pool, "echo", None, 3).await;
    // Raise caps for the bulk insert.
    sqlx::query("UPDATE apps SET max_queued = 100000, max_jobs_per_day = 100000")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO jobs (app_id, job_type, params, idempotency_key, request_hash, max_attempts) \
         SELECT $1, 'echo', '{}', 'k' || g, '\\x00', 3 FROM generate_series(1, 1000) g",
    )
    .bind(a)
    .execute(&pool)
    .await
    .unwrap();

    let mut tasks = Vec::new();
    for i in 0..8 {
        let pool = pool.clone();
        let n = node(&pool, &format!("node-{i}")).await;
        tasks.push(tokio::spawn(async move {
            let mut mine = Vec::new();
            loop {
                let got = claim(&pool, claim_req(n, "echo", 10)).await.unwrap();
                if got.is_empty() {
                    break;
                }
                mine.extend(got.into_iter().map(|j| j.id));
            }
            mine
        }));
    }
    let mut all = Vec::new();
    for t in tasks {
        all.extend(t.await.unwrap());
    }
    let unique: HashSet<_> = all.iter().copied().collect();
    assert_eq!(all.len(), 1000, "claimed count");
    assert_eq!(unique.len(), 1000, "duplicates found");
}

/// max_concurrency = 3 holds under 16 concurrent claimers.
#[sqlx::test(migrations = "../../migrations")]
async fn max_concurrency_is_exact(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    job_type(&pool, "slow", Some(3), 3).await;
    for i in 0..50 {
        make(&pool, a, "slow", &format!("k{i}")).await;
    }
    let mut tasks = Vec::new();
    for i in 0..16 {
        let pool = pool.clone();
        let n = node(&pool, &format!("node-{i}")).await;
        tasks.push(tokio::spawn(async move {
            claim(&pool, claim_req(n, "slow", 10)).await.unwrap().len()
        }));
    }
    let mut total = 0;
    for t in tasks {
        total += t.await.unwrap();
    }
    assert_eq!(total, 3);
    let running: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE state = 'RUNNING'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(running, 3);
}

// ---------------------------------------------------------------- idempotency and caps

#[sqlx::test(migrations = "../../migrations")]
async fn idempotency_key_returns_existing_or_conflicts(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let b = app(&pool, "app-b").await;
    job_type(&pool, "echo", None, 3).await;

    let Created::New(first) = create_job(&pool, new_job(a, "echo", "same")).await.unwrap() else {
        panic!()
    };
    let Created::Existing(again) = create_job(&pool, new_job(a, "echo", "same")).await.unwrap()
    else {
        panic!("expected existing")
    };
    assert_eq!(first.id, again.id);

    let mut other = new_job(a, "echo", "same");
    other.request_hash = b"different".to_vec();
    assert!(matches!(
        create_job(&pool, other).await,
        Err(QueueError::IdempotencyConflict)
    ));

    // Same key under another app is a different job.
    let Created::New(theirs) = create_job(&pool, new_job(b, "echo", "same")).await.unwrap() else {
        panic!()
    };
    assert_ne!(theirs.id, first.id);
}

#[sqlx::test(migrations = "../../migrations")]
async fn caps_and_unknown_type(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    job_type(&pool, "echo", None, 8).await;

    assert!(matches!(
        create_job(&pool, new_job(a, "nope", "k")).await,
        Err(QueueError::UnknownJobType)
    ));

    sqlx::query("UPDATE apps SET max_queued = 2")
        .execute(&pool)
        .await
        .unwrap();
    make(&pool, a, "echo", "k1").await;
    make(&pool, a, "echo", "k2").await;
    assert!(matches!(
        create_job(&pool, new_job(a, "echo", "k3")).await,
        Err(QueueError::QueueFull)
    ));

    sqlx::query("UPDATE apps SET max_queued = 100, max_jobs_per_day = 2")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        create_job(&pool, new_job(a, "echo", "k4")).await,
        Err(QueueError::DailyCap)
    ));

    sqlx::query("UPDATE apps SET enabled = false, max_jobs_per_day = 100")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        create_job(&pool, new_job(a, "echo", "k5")).await,
        Err(QueueError::AppUnavailable)
    ));
}

#[sqlx::test(migrations = "../../migrations")]
async fn max_attempts_is_min_of_type_and_app_cap(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    job_type(&pool, "echo", None, 8).await; // app cap defaults to 5
    let Created::New(j) = create_job(&pool, new_job(a, "echo", "k")).await.unwrap() else {
        panic!()
    };
    assert_eq!(j.max_attempts, 5);
}

// ---------------------------------------------------------------- complete / lease

#[sqlx::test(migrations = "../../migrations")]
async fn complete_stores_result_and_counts(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);

    complete(&pool, id, j.lease_token.unwrap(), Some(json!({"ok": true})))
        .await
        .unwrap();

    let (state, result, lease): (String, serde_json::Value, Option<Uuid>) =
        sqlx::query_as("SELECT state, result, lease_token FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "DONE");
    assert_eq!(result, json!({"ok": true}));
    assert!(lease.is_none());

    let (created, done): (i64, i64) =
        sqlx::query_as("SELECT created, done FROM job_counters WHERE app_id = $1")
            .bind(a)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((created, done), (1, 1));

    // A second complete with the same token is a late result.
    assert!(matches!(
        complete(&pool, id, j.lease_token.unwrap(), None).await,
        Err(QueueError::LeaseLost)
    ));
}

#[sqlx::test(migrations = "../../migrations")]
async fn expired_lease_rejects_late_result(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    let token = j.lease_token.unwrap();

    sqlx::query("UPDATE jobs SET lease_expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

    assert!(matches!(
        complete(&pool, id, token, None).await,
        Err(QueueError::LeaseLost)
    ));
    assert!(matches!(
        fail(&pool, id, token, fail_report(FailKind::ExitCode, true)).await,
        Err(QueueError::LeaseLost)
    ));
    // Nothing changed.
    assert_eq!(state_of(&pool, id).await, "RUNNING");
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_token_is_rejected(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = make(&pool, a, "echo", "k").await;
    claim(&pool, claim_req(n, "echo", 1)).await.unwrap();
    assert!(matches!(
        complete(&pool, id, Uuid::new_v4(), None).await,
        Err(QueueError::LeaseLost)
    ));
}

// ---------------------------------------------------------------- fail / retry / dead

#[sqlx::test(migrations = "../../migrations")]
async fn retryable_failure_waits_for_run_at(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);

    let st = fail(
        &pool,
        id,
        j.lease_token.unwrap(),
        fail_report(FailKind::ExitCode, true),
    )
    .await
    .unwrap();
    assert_eq!(st, JobState::Retrying);

    // run_at is in the future (base 10 s, jitter >= 0.5): not claimable yet.
    let wait: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM run_at - now())::float8 FROM jobs WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!((4.0..=10.0).contains(&wait), "backoff {wait}");
    assert!(
        claim(&pool, claim_req(n, "echo", 1))
            .await
            .unwrap()
            .is_empty()
    );

    sqlx::query("UPDATE jobs SET run_at = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let again = claim(&pool, claim_req(n, "echo", 1)).await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].attempt, 2);
}

#[sqlx::test(migrations = "../../migrations")]
async fn exhausted_attempts_go_dead_with_dead_letter(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 2).await;
    let id = make(&pool, a, "echo", "k").await;

    for expected in [JobState::Retrying, JobState::Dead] {
        sqlx::query("UPDATE jobs SET run_at = now() WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let j = claim(&pool, claim_req(n, "echo", 1))
            .await
            .unwrap()
            .remove(0);
        let st = fail(
            &pool,
            id,
            j.lease_token.unwrap(),
            fail_report(FailKind::Timeout, true),
        )
        .await
        .unwrap();
        assert_eq!(st, expected);
    }

    let err: String = sqlx::query_scalar("SELECT last_error FROM dead_letters WHERE job_id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(err, "boom");
    let (failed, dead): (i64, i64) =
        sqlx::query_as("SELECT failed, dead FROM job_counters WHERE app_id = $1")
            .bind(a)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((failed, dead), (2, 1));
    // Dead jobs are not claimable.
    assert!(
        claim(&pool, claim_req(n, "echo", 1))
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn non_retryable_failure_is_dead_at_once(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 5).await;
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    let st = fail(
        &pool,
        id,
        j.lease_token.unwrap(),
        fail_report(FailKind::Internal, false),
    )
    .await
    .unwrap();
    assert_eq!(st, JobState::Dead);
}

#[sqlx::test(migrations = "../../migrations")]
async fn drain_requeue_returns_job_without_using_an_attempt(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);

    let st = fail(
        &pool,
        id,
        j.lease_token.unwrap(),
        fail_report(FailKind::DrainRequeue, true),
    )
    .await
    .unwrap();
    assert_eq!(st, JobState::Pending);
    let attempt: i32 = sqlx::query_scalar("SELECT attempt FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempt, 0);
    let failed: i64 = sqlx::query_scalar("SELECT failed FROM job_counters WHERE app_id = $1")
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(failed, 0);
    assert_eq!(
        claim(&pool, claim_req(n, "echo", 1)).await.unwrap().len(),
        1
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn long_error_text_is_truncated(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    let report = FailReport {
        message: "é".repeat(10_000),
        ..fail_report(FailKind::ExitCode, true)
    };
    fail(&pool, id, j.lease_token.unwrap(), report)
        .await
        .unwrap();
    let len: i32 = sqlx::query_scalar("SELECT octet_length(error_message) FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(len <= 4096);
}

// ---------------------------------------------------------------- heartbeat / reaper

async fn lease_secs_left(pool: &PgPool, id: Uuid) -> f64 {
    sqlx::query_scalar(
        "SELECT extract(epoch FROM lease_expires_at - now())::float8 FROM jobs WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn heartbeat_extends_leases_and_reports_lost(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n1 = node(&pool, "node-1").await;
    let n2 = node(&pool, "node-2").await;
    job_type(&pool, "echo", None, 3).await;
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n1, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    let token = j.lease_token.unwrap();
    sqlx::query("UPDATE jobs SET lease_expires_at = now() + interval '2 seconds' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

    let ghost = Uuid::new_v4();
    let r = heartbeat(&pool, n1, &[(id, token), (ghost, Uuid::new_v4())], 60)
        .await
        .unwrap();
    assert_eq!(r.extended, vec![id]);
    assert_eq!(r.lost, vec![ghost]);
    assert!(lease_secs_left(&pool, id).await > 50.0);

    // Wrong token and wrong node are both "lost".
    let r = heartbeat(&pool, n1, &[(id, Uuid::new_v4())], 60)
        .await
        .unwrap();
    assert_eq!(r.lost, vec![id]);
    let r = heartbeat(&pool, n2, &[(id, token)], 60).await.unwrap();
    assert_eq!(r.lost, vec![id]);

    let seen: bool = sqlx::query_scalar("SELECT last_seen_at IS NOT NULL FROM nodes WHERE id = $1")
        .bind(n1)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(seen);
}

#[sqlx::test(migrations = "../../migrations")]
async fn heartbeat_never_extends_past_the_deadline(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await; // timeout 60 s, grace 15 s
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    let token = j.lease_token.unwrap();

    // 70 s into a 60 s job: lease capped at started + 75 s, so about 5 s left.
    sqlx::query("UPDATE jobs SET started_at = now() - interval '70 seconds' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let r = heartbeat(&pool, n, &[(id, token)], 60).await.unwrap();
    assert_eq!(r.extended, vec![id]);
    assert!(lease_secs_left(&pool, id).await < 6.0);

    // Past the deadline: lost.
    sqlx::query("UPDATE jobs SET started_at = now() - interval '80 seconds' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let r = heartbeat(&pool, n, &[(id, token)], 60).await.unwrap();
    assert_eq!(r.lost, vec![id]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn heartbeat_reports_cancel_requests(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    sqlx::query("UPDATE jobs SET cancel_requested = true WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let r = heartbeat(&pool, n, &[(id, j.lease_token.unwrap())], 60)
        .await
        .unwrap();
    assert_eq!(r.cancel, vec![id]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn reaper_requeues_expired_leases_then_kills_at_max(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 2).await;
    let id = make(&pool, a, "echo", "k").await;

    // Live leases are left alone.
    claim(&pool, claim_req(n, "echo", 1)).await.unwrap();
    assert_eq!(reap_expired(&pool, 100).await.unwrap(), 0);

    for (expected, outcome_rows) in [("PENDING", 1_i64), ("DEAD", 2)] {
        sqlx::query("UPDATE jobs SET lease_expires_at = now() - interval '1 second' WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(reap_expired(&pool, 100).await.unwrap(), 1);
        assert_eq!(state_of(&pool, id).await, expected);
        let n_exp: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM job_attempts WHERE job_id = $1 AND outcome = 'lease_expired'",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n_exp, outcome_rows);
        if expected == "PENDING" {
            assert_eq!(
                claim(&pool, claim_req(n, "echo", 1)).await.unwrap().len(),
                1
            );
        }
    }
    let dl: i64 = sqlx::query_scalar("SELECT count(*) FROM dead_letters WHERE job_id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(dl, 1);
}
