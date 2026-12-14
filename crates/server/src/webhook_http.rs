//! Real webhook sender: SSRF check, pinned IP, no redirects, HMAC signature.
//! Blocked destinations are logged to the audit log (system actor).

use std::time::Duration;

use hiver_core::sign;
use sqlx::PgPool;

use crate::{
    audit::{self, ActorType, Entry},
    crypto::Crypto,
    ssrf::{self, Resolver, SystemResolver},
    webhook::{Delivery, Sender},
};

pub struct HttpSender<R = SystemResolver> {
    pool: PgPool,
    crypto: std::sync::Arc<Crypto>,
    resolver: R,
}

impl HttpSender {
    pub fn new(pool: PgPool, crypto: std::sync::Arc<Crypto>) -> Self {
        Self {
            pool,
            crypto,
            resolver: SystemResolver,
        }
    }
}

impl<R: Resolver> HttpSender<R> {
    pub fn with_resolver(pool: PgPool, crypto: std::sync::Arc<Crypto>, resolver: R) -> Self {
        Self {
            pool,
            crypto,
            resolver,
        }
    }

    async fn log_block(&self, d: &Delivery, why: &str) {
        let Ok(mut tx) = self.pool.begin().await else {
            return;
        };
        let id = d.app_id.to_string();
        let _ = audit::record(
            &mut tx,
            Entry {
                actor: ActorType::System,
                actor_id: "webhook",
                action: "webhook.blocked",
                target: Some(("app", &id)),
                details: serde_json::json!({ "reason": why, "delivery_id": d.delivery_id }),
            },
        )
        .await;
        let _ = tx.commit().await;
    }
}

/// Headers an app verifies. Pure, so it is unit-tested without a network.
pub fn headers(secret: &[u8], d: &Delivery, body: &[u8], now: i64) -> [(&'static str, String); 3] {
    [
        ("x-hiver-event", d.event.clone()),
        ("x-hiver-delivery", d.delivery_id.to_string()),
        ("x-hiver-signature", sign::sign(secret, now, body)),
    ]
}

impl<R: Resolver> Sender for HttpSender<R> {
    async fn send(&self, d: &Delivery) -> Result<u16, String> {
        let target = match ssrf::check_url(&d.url, &self.resolver).await {
            Ok(t) => t,
            Err(e) => {
                self.log_block(d, &e.to_string()).await;
                return Err(e.to_string());
            }
        };
        let enc: Option<(Vec<u8>,)> = sqlx::query_as(
            "SELECT webhook_secret_enc FROM apps WHERE id = $1 AND webhook_secret_enc IS NOT NULL",
        )
        .bind(d.app_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let (enc,) = enc.ok_or("no webhook secret set")?;
        let secret = self
            .crypto
            .decrypt(&enc, d.app_id.as_bytes())
            .map_err(|e| e.to_string())?;

        let body = serde_json::to_vec(&d.body()).map_err(|e| e.to_string())?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        // resolve() pins the checked address: the client never does its own DNS lookup.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .resolve(&target.host, target.addr)
            .build()
            .map_err(|e| e.to_string())?;
        let mut req = client
            .post(target.url)
            .header("content-type", "application/json")
            .body(body.clone());
        for (k, v) in headers(&secret, d, &body, now) {
            req = req.header(k, v);
        }
        req.send()
            .await
            .map(|r| r.status().as_u16())
            .map_err(|e| format!("send failed: {}", e.without_url()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn signature_header_verifies() {
        let d = Delivery {
            id: 1,
            delivery_id: Uuid::new_v4(),
            app_id: Uuid::new_v4(),
            url: "https://x.example.com/h".into(),
            event: "job.done".into(),
            job_id: Uuid::new_v4(),
            job_type: "echo".into(),
            state: "DONE".into(),
            finished_at: None,
            attempts: 1,
        };
        let body = serde_json::to_vec(&d.body()).unwrap();
        let h = headers(b"secret", &d, &body, 1_700_000_000);
        assert_eq!(h[0].1, "job.done");
        assert_eq!(h[1].1, d.delivery_id.to_string());
        assert!(sign::verify(b"secret", &h[2].1, &body, 1_700_000_010, 300).is_ok());
        assert!(sign::verify(b"other", &h[2].1, &body, 1_700_000_010, 300).is_err());
    }
}
