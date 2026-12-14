//! Retry, backoff, dead-letter queue, replay, cancel, audit, webhook outbox.

use std::sync::Mutex;

use hiver_core::job::{FailKind, JobState};
use hiver_server::{
    queue::{self, QueueError, claim, complete, fail, heartbeat},
    webhook::{self, Delivery, Sender},
};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

mod common;
use common::*;

async fn row(pool: &PgPool) -> (String, i32, Option<i32>) {
    sqlx::query_as("SELECT state, attempts, last_status FROM webhook_outbox")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn set_webhook(pool: &PgPool) {
    sqlx::query("UPDATE apps SET webhook_url = 'https://app.example.com/hook'")
        .execute(pool)
        .await
        .unwrap();
}

async fn outbox(pool: &PgPool, job: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT event FROM webhook_outbox WHERE job_id = $1 ORDER BY id")
        .bind(job)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Make a job and fail it until it is dead. Returns its id.
async fn kill_job(pool: &PgPool, app_id: Uuid, node_id: Uuid, key: &str) -> Uuid {
    let id = make(pool, app_id, "echo", key).await;
    sqlx::query("UPDATE jobs SET run_at = now() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    let j = claim(pool, claim_req(node_id, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    let st = fail(
        pool,
        id,
        j.lease_token.unwrap(),
        fail_report(FailKind::Internal, false),
    )
    .await
    .unwrap();
    assert_eq!(st, JobState::Dead);
    id
}

// ---------------------------------------------------------------- backoff

/// max_attempts = 5: four RETRYING (each wait inside the jitter band), then DEAD.
#[sqlx::test(migrations = "../../migrations")]
async fn always_failing_job_backs_off_then_dies(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 5).await; // base 10 s, cap 3600 s
    let id = make(&pool, a, "echo", "k").await;

    for attempt in 1..=5 {
        sqlx::query("UPDATE jobs SET run_at = now() WHERE id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let j = claim(&pool, claim_req(n, "echo", 1))
            .await
            .unwrap()
            .remove(0);
        assert_eq!(j.attempt, attempt);
        let st = fail(
            &pool,
            id,
            j.lease_token.unwrap(),
            fail_report(FailKind::ExitCode, true),
        )
        .await
        .unwrap();

        if attempt < 5 {
            assert_eq!(st, JobState::Retrying, "attempt {attempt}");
            let wait: f64 = sqlx::query_scalar(
                "SELECT extract(epoch FROM run_at - now())::float8 FROM jobs WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            let full = f64::from(10 * 2_u32.pow(u32::try_from(attempt).unwrap() - 1));
            assert!(
                wait >= full * 0.5 - 1.0 && wait <= full + 0.5,
                "attempt {attempt}: wait {wait:.1}s outside [{:.1}, {full}]",
                full * 0.5
            );
        } else {
            assert_eq!(st, JobState::Dead);
        }
    }
    let history: serde_json::Value =
        sqlx::query_scalar("SELECT error_history FROM dead_letters WHERE job_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(history.as_array().unwrap().len(), 5, "{history}");
    assert_eq!(history[4]["outcome"], "failed");
}

// ---------------------------------------------------------------- replay and DLQ

#[sqlx::test(migrations = "../../migrations")]
async fn replay_resets_the_job_and_writes_an_audit_row(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = kill_job(&pool, a, n, "k").await;

    queue::replay_dead(&pool, id, "me@example.com")
        .await
        .unwrap();

    let (state, attempt, err): (String, i32, Option<String>) =
        sqlx::query_as("SELECT state, attempt, error_message FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((state.as_str(), attempt, err), ("PENDING", 0, None));
    let (actor, action, target): (String, String, String) =
        sqlx::query_as("SELECT actor_id, action, target_id FROM audit_log")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (actor.as_str(), action.as_str(), target),
        ("me@example.com", "dlq.replay", id.to_string())
    );
    let by: Option<String> =
        sqlx::query_scalar("SELECT replayed_by FROM dead_letters WHERE job_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(by.as_deref(), Some("me@example.com"));

    // Runs again from attempt 1, and leaves the DLQ list.
    assert!(
        queue::list_dead(&pool, 10)
            .await
            .unwrap()
            .iter()
            .all(|d| d.job_id != id)
    );
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    assert_eq!((j.id, j.attempt), (id, 1));

    // Only DEAD jobs can be replayed.
    assert!(matches!(
        queue::replay_dead(&pool, id, "me@example.com").await,
        Err(QueueError::Transition(_))
    ));
    assert!(matches!(
        queue::replay_dead(&pool, Uuid::new_v4(), "me").await,
        Err(QueueError::NotFound)
    ));
}

#[sqlx::test(migrations = "../../migrations")]
async fn dlq_list_and_discard(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let d1 = kill_job(&pool, a, n, "k1").await;
    let d2 = kill_job(&pool, a, n, "k2").await;
    let live = make(&pool, a, "echo", "k3").await;

    let listed: Vec<Uuid> = queue::list_dead(&pool, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.job_id)
        .collect();
    assert_eq!(listed.len(), 2);
    assert!(listed.contains(&d1) && listed.contains(&d2) && !listed.contains(&live));
    let entry = &queue::list_dead(&pool, 10).await.unwrap()[0];
    assert_eq!(entry.last_error, "boom");
    assert_eq!(entry.job_type, "echo");

    queue::discard_dead(&pool, d1, "me@example.com")
        .await
        .unwrap();
    let listed: Vec<Uuid> = queue::list_dead(&pool, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.job_id)
        .collect();
    assert_eq!(listed, vec![d2]);
    assert_eq!(state_of(&pool, d1).await, "DEAD"); // still dead
    assert!(matches!(
        queue::discard_dead(&pool, d1, "me").await,
        Err(QueueError::NotFound)
    ));
    assert!(matches!(
        queue::discard_dead(&pool, live, "me").await,
        Err(QueueError::NotFound)
    ));

    queue::replay_dead(&pool, d2, "me@example.com")
        .await
        .unwrap();
    assert!(queue::list_dead(&pool, 10).await.unwrap().is_empty());
    let actions: Vec<String> = sqlx::query_scalar("SELECT action FROM audit_log ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(actions, ["dlq.discard", "dlq.replay"]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn audit_log_is_append_only(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    let id = kill_job(&pool, a, n, "k").await;
    queue::replay_dead(&pool, id, "me").await.unwrap();

    assert!(
        sqlx::query("UPDATE audit_log SET actor_id = 'x'")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM audit_log")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("TRUNCATE audit_log")
            .execute(&pool)
            .await
            .is_err()
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1);

    // The yearly prune opts in inside its own transaction.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT set_config('hiver.audit_prune', 'on', true)")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("DELETE FROM audit_log")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

// ---------------------------------------------------------------- cancel

#[sqlx::test(migrations = "../../migrations")]
async fn cancel_rules(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let b = app(&pool, "app-b").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;

    // Pending: canceled at once. Idempotent. Not claimable. Other apps cannot see it.
    let p = make(&pool, a, "echo", "p").await;
    assert!(matches!(
        queue::cancel_job(&pool, b, p).await,
        Err(QueueError::NotFound)
    ));
    assert_eq!(
        queue::cancel_job(&pool, a, p).await.unwrap(),
        JobState::Canceled
    );
    assert_eq!(
        queue::cancel_job(&pool, a, p).await.unwrap(),
        JobState::Canceled
    );
    assert!(
        claim(&pool, claim_req(n, "echo", 1))
            .await
            .unwrap()
            .is_empty()
    );
    let fin: bool = sqlx::query_scalar("SELECT finished_at IS NOT NULL FROM jobs WHERE id = $1")
        .bind(p)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(fin);

    // Running: flagged. The agent learns at its next heartbeat, kills it, reports `canceled`.
    let r = make(&pool, a, "echo", "r").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        queue::cancel_job(&pool, a, r).await.unwrap(),
        JobState::Running
    );
    let hb = heartbeat(&pool, n, &[(r, j.lease_token.unwrap())], 60)
        .await
        .unwrap();
    assert_eq!(hb.cancel, vec![r]);
    let st = fail(
        &pool,
        r,
        j.lease_token.unwrap(),
        fail_report(FailKind::Canceled, false),
    )
    .await
    .unwrap();
    assert_eq!(st, JobState::Canceled);

    // Done jobs cannot be canceled.
    let d = make(&pool, a, "echo", "d").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    complete(&pool, d, j.lease_token.unwrap(), None)
        .await
        .unwrap();
    assert!(matches!(
        queue::cancel_job(&pool, a, d).await,
        Err(QueueError::Transition(_))
    ));
}

// ---------------------------------------------------------------- outbox

#[sqlx::test(migrations = "../../migrations")]
async fn outbox_rows_follow_state_changes(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;

    // No webhook URL: nothing is queued.
    let quiet = make(&pool, a, "echo", "quiet").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    complete(&pool, quiet, j.lease_token.unwrap(), None)
        .await
        .unwrap();
    assert!(outbox(&pool, quiet).await.is_empty());

    set_webhook(&pool).await;
    let done = make(&pool, a, "echo", "done").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    complete(&pool, done, j.lease_token.unwrap(), Some(json!({})))
        .await
        .unwrap();
    assert_eq!(outbox(&pool, done).await, ["job.done"]);

    let dead = kill_job(&pool, a, n, "dead").await;
    assert_eq!(outbox(&pool, dead).await, ["job.dead"]);

    let canceled = make(&pool, a, "echo", "canceled").await;
    queue::cancel_job(&pool, a, canceled).await.unwrap();
    assert_eq!(outbox(&pool, canceled).await, ["job.canceled"]);

    // A retry that is not final queues nothing.
    let retry = make(&pool, a, "echo", "retry").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    fail(
        &pool,
        retry,
        j.lease_token.unwrap(),
        fail_report(FailKind::ExitCode, true),
    )
    .await
    .unwrap();
    assert!(outbox(&pool, retry).await.is_empty());
}

#[sqlx::test(migrations = "../../migrations")]
async fn lease_expiry_death_queues_a_webhook(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 1).await; // one attempt only
    set_webhook(&pool).await;
    let id = make(&pool, a, "echo", "k").await;
    claim(&pool, claim_req(n, "echo", 1)).await.unwrap();
    sqlx::query("UPDATE jobs SET lease_expires_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    queue::reap_expired(&pool, 10).await.unwrap();
    assert_eq!(state_of(&pool, id).await, "DEAD");
    assert_eq!(outbox(&pool, id).await, ["job.dead"]);
}

struct Mock {
    answers: Mutex<Vec<Result<u16, String>>>,
    seen: Mutex<Vec<Delivery>>,
}

impl Mock {
    fn new(answers: Vec<Result<u16, String>>) -> Self {
        Self {
            answers: Mutex::new(answers),
            seen: Mutex::new(vec![]),
        }
    }
}

impl Sender for Mock {
    async fn send(&self, d: &Delivery) -> Result<u16, String> {
        self.seen.lock().unwrap().push(d.clone());
        let mut a = self.answers.lock().unwrap();
        if a.len() > 1 {
            a.remove(0)
        } else {
            a[0].clone()
        }
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn delivery_worker_sends_retries_and_gives_up(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    let n = node(&pool, "node-1").await;
    job_type(&pool, "echo", None, 3).await;
    set_webhook(&pool).await;
    let id = make(&pool, a, "echo", "k").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    complete(
        &pool,
        id,
        j.lease_token.unwrap(),
        Some(json!({"secret": "x"})),
    )
    .await
    .unwrap();

    // 500 then network error: stays pending, waits for the next try.
    let mock = Mock::new(vec![Ok(500), Err("connection refused".into())]);
    assert_eq!(webhook::deliver_due(&pool, &mock, 10).await.unwrap(), 1);
    assert_eq!(row(&pool).await, ("pending".into(), 1, Some(500)));
    // Not due yet: a second pass sends nothing.
    assert_eq!(webhook::deliver_due(&pool, &mock, 10).await.unwrap(), 0);

    // Body has no result data and the delivery id is stable across tries.
    let d = mock.seen.lock().unwrap()[0].clone();
    let body = d.body();
    assert_eq!(body["event"], "job.done");
    assert_eq!(body["job_id"], id.to_string());
    assert_eq!(body["state"], "DONE");
    assert!(body.get("result").is_none() && !body.to_string().contains("secret"));
    assert_eq!(d.url, "https://app.example.com/hook");

    // Keep failing until the cap.
    for _ in 1..webhook::MAX_ATTEMPTS {
        sqlx::query("UPDATE webhook_outbox SET next_attempt_at = now()")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(webhook::deliver_due(&pool, &mock, 10).await.unwrap(), 1);
    }
    let (state, attempts, _) = row(&pool).await;
    assert_eq!(
        (state.as_str(), attempts),
        ("failed", webhook::MAX_ATTEMPTS)
    );
    let ids: std::collections::HashSet<_> = mock
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|d| d.delivery_id)
        .collect();
    assert_eq!(ids.len(), 1);

    // A second job succeeds on the first try.
    let id2 = make(&pool, a, "echo", "k2").await;
    let j = claim(&pool, claim_req(n, "echo", 1))
        .await
        .unwrap()
        .remove(0);
    complete(&pool, id2, j.lease_token.unwrap(), None)
        .await
        .unwrap();
    let ok = Mock::new(vec![Ok(204)]);
    assert_eq!(webhook::deliver_due(&pool, &ok, 10).await.unwrap(), 1);
    let sent: String = sqlx::query_scalar("SELECT state FROM webhook_outbox WHERE job_id = $1")
        .bind(id2)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sent, "sent");
}

/// Two workers at once never send the same row twice.
#[sqlx::test(migrations = "../../migrations")]
async fn concurrent_delivery_workers_do_not_double_send(pool: PgPool) {
    let a = app(&pool, "app-a").await;
    job_type(&pool, "echo", None, 3).await;
    set_webhook(&pool).await;
    sqlx::query("UPDATE apps SET max_queued = 100000, max_jobs_per_day = 100000")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO jobs (app_id, job_type, params, idempotency_key, request_hash, max_attempts, state, finished_at) \
         SELECT $1, 'echo', '{}', 'k' || g, '\\x00', 3, 'DONE', now() FROM generate_series(1, 200) g",
    )
    .bind(a)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO webhook_outbox (job_id, app_id, event) SELECT id, app_id, 'job.done' FROM jobs")
        .execute(&pool)
        .await
        .unwrap();

    let mock = std::sync::Arc::new(Mock::new(vec![Ok(200)]));
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let (pool, mock) = (pool.clone(), mock.clone());
        tasks.push(tokio::spawn(async move {
            while webhook::deliver_due(&pool, &*mock, 10).await.unwrap() > 0 {}
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let seen = mock.seen.lock().unwrap();
    let unique: std::collections::HashSet<_> = seen.iter().map(|d| d.delivery_id).collect();
    assert_eq!(seen.len(), 200);
    assert_eq!(unique.len(), 200);
}
