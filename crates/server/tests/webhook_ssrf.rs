//! Webhooks must never reach private addresses, and every block is logged.

use std::{collections::HashMap, net::IpAddr, sync::Arc};

use hiver_server::{crypto::Crypto, ssrf::Resolver, webhook, webhook_http::HttpSender};
use sqlx::PgPool;
use uuid::Uuid;

mod common;
use common::*;

struct Fixed(HashMap<&'static str, Vec<IpAddr>>);
impl Resolver for Fixed {
    async fn resolve(&self, host: &str, _: u16) -> std::io::Result<Vec<IpAddr>> {
        self.0
            .get(host)
            .cloned()
            .ok_or_else(|| std::io::Error::other("nxdomain"))
    }
}

async fn queue_webhook(pool: &PgPool, app_id: Uuid, url: &str, key: &str) {
    sqlx::query("UPDATE apps SET webhook_url = $2 WHERE id = $1")
        .bind(app_id)
        .bind(url)
        .execute(pool)
        .await
        .unwrap();
    let job = make(pool, app_id, "t", key).await;
    sqlx::query("INSERT INTO webhook_outbox (job_id, app_id, event) VALUES ($1, $2, 'job.done')")
        .bind(job)
        .bind(app_id)
        .execute(pool)
        .await
        .unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn private_destinations_are_refused_and_logged(pool: PgPool) {
    job_type(&pool, "t", None, 3).await;
    let app_id = app(&pool, "app-a").await;
    // The check runs at send time, so URLs that passed syntax checks still get stopped.
    let urls = [
        "https://127.0.0.1/hook",
        "https://10.0.0.1/hook",
        "https://169.254.169.254/latest/meta-data/",
        "https://[::1]/hook",
        "https://rebind.example.com/hook", // resolves to a private address
        "https://mixed.example.com/hook",  // one public, one private record
    ];
    for (i, u) in urls.iter().enumerate() {
        queue_webhook(&pool, app_id, u, &format!("w{i}")).await;
    }
    let resolver = Fixed(HashMap::from([
        ("rebind.example.com", vec!["192.168.1.10".parse().unwrap()]),
        (
            "mixed.example.com",
            vec![
                "93.184.216.34".parse().unwrap(),
                "10.1.1.1".parse().unwrap(),
            ],
        ),
    ]));
    let sender = HttpSender::with_resolver(pool.clone(), Arc::new(Crypto::new(&[1; 32])), resolver);

    // Each URL is on the same app row, so set it per delivery by running one at a time.
    for u in urls {
        sqlx::query("UPDATE apps SET webhook_url = $2 WHERE id = $1")
            .bind(app_id)
            .bind(u)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE webhook_outbox SET next_attempt_at = now() WHERE state = 'pending'")
            .execute(&pool)
            .await
            .unwrap();
        webhook::deliver_due(&pool, &sender, 50).await.unwrap();
    }

    let sent: i64 = sqlx::query_scalar("SELECT count(*) FROM webhook_outbox WHERE state = 'sent'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sent, 0, "nothing was delivered");
    let errors: Vec<String> =
        sqlx::query_scalar("SELECT last_error FROM webhook_outbox WHERE last_error IS NOT NULL")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        !errors.is_empty() && errors.iter().all(|e| e.starts_with("blocked")),
        "{errors:?}"
    );
    let blocked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'webhook.blocked' AND target_id = $1",
    )
    .bind(app_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        blocked >= i64::try_from(urls.len()).unwrap(),
        "every refusal is audited, got {blocked}"
    );
}
