//! Retention purge and stuck OS runs.

use hiver_server::{
    blobs::BlobStore,
    maintenance,
    queue::{NewJob, create_job},
};
use sqlx::PgPool;
use uuid::Uuid;

async fn app(pool: &PgPool) -> Uuid {
    hiver_server::registry::sync(pool).await.unwrap();
    sqlx::query_scalar("INSERT INTO apps (name, sso_client_id, allowed_job_types) VALUES ('app-a','a.access','{echo}') RETURNING id").fetch_one(pool).await.unwrap()
}

async fn job(pool: &PgPool, app: Uuid, state: &str, age_days: i32) -> Uuid {
    let created = create_job(
        pool,
        NewJob {
            app_id: app,
            job_type: "echo".into(),
            params: serde_json::json!({}),
            idempotency_key: Uuid::new_v4().to_string(),
            request_hash: vec![1],
            priority: 5,
            inputs: vec![],
        },
    )
    .await
    .unwrap();
    let id = match created {
        hiver_server::queue::Created::New(j) | hiver_server::queue::Created::Existing(j) => j.id,
    };
    // Set the final state in one statement so the RUNNING check does not apply.
    sqlx::query("UPDATE jobs SET state=$2, finished_at = now() - make_interval(days => $3), updated_at = now() - make_interval(days => $3) WHERE id=$1").bind(id).bind(state).bind(age_days).execute(pool).await.unwrap();
    id
}

async fn blob(
    pool: &PgPool,
    store: &BlobStore,
    app: Uuid,
    expired: bool,
) -> (Uuid, std::path::PathBuf) {
    let st = store
        .write(futures_util::stream::iter([Ok::<_, ()>(
            bytes::Bytes::from_static(b"data"),
        )]))
        .await
        .unwrap();
    sqlx::query("INSERT INTO blobs (id, app_id, kind, sha256, size_bytes, rel_path, expires_at) VALUES ($1,$2,'output',$3,4,$4, now() + CASE WHEN $5 THEN interval '-1 hour' ELSE interval '1 hour' END)")
        .bind(st.id).bind(app).bind(&st.sha256).bind(&st.rel_path).bind(expired).execute(pool).await.unwrap();
    (st.id, store.path(&st.rel_path))
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn purge_follows_the_retention_rules(pool: PgPool) {
    let store = BlobStore::new(
        std::env::temp_dir().join(format!("hiver-m-{}", Uuid::new_v4())),
        1 << 20,
        &[7; 32],
    )
    .await
    .unwrap();
    let a = app(&pool).await;
    for (state, age) in [
        ("DONE", 31),
        ("DONE", 29),
        ("CANCELED", 31),
        ("DEAD", 31),
        ("DEAD", 91),
        ("PENDING", 400),
    ] {
        let id = job(&pool, a, state, age).await;
        sqlx::query("INSERT INTO webhook_outbox (job_id, app_id, event, state, sent_at) VALUES ($1,$2,'job.done','sent', now() - interval '8 days')").bind(id).bind(a).execute(&pool).await.unwrap();
    }
    let (old, old_path) = blob(&pool, &store, a, true).await;
    let (live, live_path) = blob(&pool, &store, a, false).await;
    // An expired input that a pending job still needs stays.
    let (held, held_path) = blob(&pool, &store, a, true).await;
    let pending = job(&pool, a, "PENDING", 0).await;
    sqlx::query("INSERT INTO job_inputs (job_id, blob_id) VALUES ($1,$2)")
        .bind(pending)
        .bind(held)
        .execute(&pool)
        .await
        .unwrap();
    // A fresh sent row and a pending row are not touched.
    sqlx::query("INSERT INTO webhook_outbox (job_id, app_id, event, state, sent_at) VALUES ($1,$2,'job.done','sent', now())").bind(pending).bind(a).execute(&pool).await.unwrap();

    let p = maintenance::purge(&pool, &store).await.unwrap();
    assert_eq!((p.jobs, p.blobs), (3, 1));
    assert_eq!(
        count(&pool, "SELECT count(*) FROM jobs WHERE state='DONE'").await,
        1
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM jobs WHERE state='DEAD'").await,
        1
    );
    assert!(!old_path.exists() && live_path.exists() && held_path.exists());
    assert_eq!(
        count(
            &pool,
            &format!("SELECT count(*) FROM blobs WHERE id = '{old}'")
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            &format!("SELECT count(*) FROM blobs WHERE id = '{live}'")
        )
        .await,
        1
    );
    // Old sent rows go (with their job or by age). Only the fresh one stays.
    assert_eq!(count(&pool, "SELECT count(*) FROM webhook_outbox").await, 1);
    assert_eq!(
        maintenance::purge(&pool, &store).await.unwrap(),
        maintenance::Purged::default(),
        "second run does nothing"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn old_sent_outbox_rows_of_live_jobs_are_purged(pool: PgPool) {
    let store = BlobStore::new(
        std::env::temp_dir().join(format!("hiver-m-{}", Uuid::new_v4())),
        1 << 20,
        &[7; 32],
    )
    .await
    .unwrap();
    let a = app(&pool).await;
    let j = job(&pool, a, "DONE", 1).await;
    sqlx::query("INSERT INTO webhook_outbox (job_id, app_id, event, state, sent_at) VALUES ($1,$2,'job.done','sent', now() - interval '8 days'), ($1,$2,'job.done','pending', NULL)").bind(j).bind(a).execute(&pool).await.unwrap();
    assert_eq!(maintenance::purge(&pool, &store).await.unwrap().outbox, 1);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM webhook_outbox WHERE state='pending'"
        )
        .await,
        1
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn stuck_runs_fail_and_free_the_slot(pool: PgPool) {
    let node = |n: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>("INSERT INTO nodes (name, token_prefix, token_hash, draining) VALUES ($1,$1,'\\x01', true) RETURNING id").bind(n).fetch_one(&pool).await.unwrap()
        }
    };
    let (n1, n2, n3) = (node("n1").await, node("n2").await, node("n3").await);
    let run = |n: Uuid, state: &'static str, hours: i32| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>("INSERT INTO os_update_runs (node_id, state, started_by, state_since) VALUES ($1,$2,'t', now() - make_interval(hours => $3)) RETURNING id").bind(n).bind(state).bind(hours).fetch_one(&pool).await.unwrap()
        }
    };
    let stuck = run(n1, "INSTALLING", 3).await;
    let fresh = run(n2, "AWAITING_APPROVAL", 1).await;
    let waiting = run(n3, "AWAITING_APPROVAL", 25).await;
    sqlx::query("INSERT INTO node_commands (node_id, run_id, kind, state, created_by) VALUES ($1,$2,'os_install','sent','t')").bind(n1).bind(stuck).execute(&pool).await.ok();

    let n = maintenance::expire_stuck_runs(&pool).await.unwrap();
    let st = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT state FROM os_update_runs WHERE id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        (st(stuck).await, st(fresh).await, st(waiting).await),
        ("FAILED".into(), "AWAITING_APPROVAL".into(), "FAILED".into())
    );
    assert_eq!(n, 2);
    assert_eq!(
        count(
            &pool,
            &format!("SELECT count(*) FROM nodes WHERE draining AND id IN ('{n1}','{n3}')")
        )
        .await,
        0,
        "drain lifted"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM audit_log WHERE action = 'os.run.timeout'"
        )
        .await,
        2
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM node_commands WHERE state IN ('queued','sent')"
        )
        .await,
        0
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn expired_output_blob_of_an_unfinished_job_is_kept(pool: PgPool) {
    let store = BlobStore::new(
        std::env::temp_dir().join(format!("hiver-m-{}", Uuid::new_v4())),
        1 << 20,
        &[7; 32],
    )
    .await
    .unwrap();
    let a = app(&pool).await;
    let j = job(&pool, a, "PENDING", 0).await;
    let (b, path) = blob(&pool, &store, a, true).await;
    sqlx::query("UPDATE blobs SET job_id = $2 WHERE id = $1")
        .bind(b)
        .bind(j)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(maintenance::purge(&pool, &store).await.unwrap().blobs, 0);
    assert!(path.exists());
    sqlx::query("UPDATE jobs SET state = 'DONE'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(maintenance::purge(&pool, &store).await.unwrap().blobs, 1);
    assert!(!path.exists());
}
