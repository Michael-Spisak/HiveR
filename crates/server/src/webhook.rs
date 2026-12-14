//! Webhook delivery worker. Reads the outbox, calls a [`Sender`], records the result.
//!
//! Delivery is at-least-once: a crash between send and bookkeeping re-sends after the visibility
//! timeout. Receivers dedupe on `delivery_id`. Rows are never held locked during the HTTP call.
//!
//! The real HTTP sender (HMAC header, SSRF-safe client, pinned IP) arrives in Step 4.

use hiver_core::backoff;
use sqlx::PgPool;
use uuid::Uuid;

/// Give up after this many tries (about 1 day of backoff at a 1 h cap).
pub const MAX_ATTEMPTS: i32 = 8;
/// A claimed row is invisible to other workers for this long.
const VISIBILITY_SECS: f64 = 60.0;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Delivery {
    pub id: i64,
    pub delivery_id: Uuid,
    pub app_id: Uuid,
    pub url: String,
    pub event: String,
    pub job_id: Uuid,
    pub job_type: String,
    pub state: String,
    pub finished_at: Option<time::OffsetDateTime>,
    pub attempts: i32,
}

impl Delivery {
    /// Body sent to the app. No result data: the app fetches it with `GET /v1/jobs/{id}`.
    pub fn body(&self) -> serde_json::Value {
        serde_json::json!({
            "event": self.event,
            "job_id": self.job_id,
            "job_type": self.job_type,
            "state": self.state,
            "finished_at": self.finished_at.map(|t| t.format(&time::format_description::well_known::Rfc3339).unwrap_or_default()),
        })
    }
}

pub trait Sender: Send + Sync {
    /// `Ok(status)` for any HTTP answer, `Err` for a network or policy failure. 2xx is success.
    fn send(&self, d: &Delivery) -> impl Future<Output = Result<u16, String>> + Send;
}

/// Take up to `limit` due deliveries, send them, record the outcome. Returns how many were tried.
pub async fn deliver_due<S: Sender>(
    pool: &PgPool,
    sender: &S,
    limit: i64,
) -> Result<usize, sqlx::Error> {
    let due: Vec<Delivery> = sqlx::query_as(
        "WITH picked AS ( \
           SELECT id FROM webhook_outbox \
           WHERE state = 'pending' AND next_attempt_at <= now() \
           ORDER BY next_attempt_at FOR UPDATE SKIP LOCKED LIMIT $1) \
         UPDATE webhook_outbox o SET attempts = o.attempts + 1, \
           next_attempt_at = now() + make_interval(secs => $2) \
         FROM picked, jobs j, apps a \
         WHERE o.id = picked.id AND j.id = o.job_id AND a.id = o.app_id AND a.webhook_url IS NOT NULL \
         RETURNING o.id, o.delivery_id, o.app_id, a.webhook_url AS url, o.event, o.job_id, \
                   j.job_type, j.state, j.finished_at, o.attempts",
    )
    .bind(limit)
    .bind(VISIBILITY_SECS)
    .fetch_all(pool)
    .await?;

    for d in &due {
        match sender.send(d).await {
            Ok(status) if (200..300).contains(&status) => {
                sqlx::query(
                    "UPDATE webhook_outbox SET state = 'sent', sent_at = now(), last_status = $2, last_error = NULL WHERE id = $1",
                )
                .bind(d.id)
                .bind(i32::from(status))
                .execute(pool)
                .await?;
            }
            other => {
                let (status, error) = match other {
                    Ok(s) => (Some(i32::from(s)), format!("receiver answered {s}")),
                    Err(e) => (None, e),
                };
                let delay =
                    backoff::delay_secs_random(u32::try_from(d.attempts).unwrap_or(1), 10, 3600);
                sqlx::query(
                    "UPDATE webhook_outbox SET last_status = $2, last_error = $3, \
                       state = CASE WHEN attempts >= $4 THEN 'failed' ELSE 'pending' END, \
                       next_attempt_at = now() + make_interval(secs => $5) \
                     WHERE id = $1",
                )
                .bind(d.id)
                .bind(status)
                .bind(error.chars().take(500).collect::<String>())
                .bind(MAX_ATTEMPTS)
                .bind(delay)
                .execute(pool)
                .await?;
            }
        }
    }
    Ok(due.len())
}
