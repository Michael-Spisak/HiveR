//! Read-only queries for the dashboard. Static SQL. Ages are computed by the database clock.

use sqlx::PgPool;
use uuid::Uuid;

/// "5s", "3m", "2h", "4d".
pub fn ago(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

#[derive(sqlx::FromRow)]
pub struct NodeRow {
    pub name: String,
    pub os: Option<String>,
    pub agent_version: Option<String>,
    pub active_jobs: i32,
    pub cpu_pct: Option<f32>,
    pub ram_total_mb: Option<i32>,
    pub ram_free_mb: Option<i32>,
    pub disk_free_mb: Option<i64>,
    pub draining: bool,
    pub enabled: bool,
    pub online: bool,
    pub seen_ago: Option<i64>,
}

impl NodeRow {
    pub fn status(&self) -> &'static str {
        match (self.enabled, self.online, self.draining) {
            (false, _, _) => "disabled",
            (_, false, _) => "offline",
            (_, _, true) => "draining",
            _ => "online",
        }
    }
    pub fn cpu(&self) -> String {
        self.cpu_pct.map_or("-".into(), |c| format!("{c:.0}%"))
    }
    pub fn ram(&self) -> String {
        match (self.ram_total_mb, self.ram_free_mb) {
            (Some(t), Some(f)) if t > 0 => format!(
                "{:.1} / {:.1} GB free",
                f64::from(f) / 1024.0,
                f64::from(t) / 1024.0
            ),
            _ => "-".into(),
        }
    }
    pub fn disk(&self) -> String {
        self.disk_free_mb
            .map_or("-".into(), |d| format!("{:.0} GB free", d as f64 / 1024.0))
    }
    pub fn seen(&self) -> String {
        self.seen_ago
            .map_or("never".into(), |s| format!("{} ago", ago(s)))
    }
}

pub async fn nodes(pool: &PgPool) -> Result<Vec<NodeRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT name, os, agent_version, active_jobs, cpu_pct, ram_total_mb, ram_free_mb, disk_free_mb, draining, enabled, \
                COALESCE(last_seen_at > now() - interval '45 seconds', false) AS online, \
                EXTRACT(EPOCH FROM now() - last_seen_at)::bigint AS seen_ago \
         FROM nodes WHERE revoked_at IS NULL ORDER BY name",
    )
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow)]
pub struct RunningRow {
    pub id: Uuid,
    pub job_type: String,
    pub attempt: i32,
    pub max_attempts: i32,
    pub node: Option<String>,
    pub running_for: Option<i64>,
}

impl RunningRow {
    pub fn runtime(&self) -> String {
        self.running_for.map_or("-".into(), ago)
    }
}

pub async fn running(pool: &PgPool) -> Result<Vec<RunningRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT j.id, j.job_type, j.attempt, j.max_attempts, n.name AS node, \
                EXTRACT(EPOCH FROM now() - j.started_at)::bigint AS running_for \
         FROM jobs j LEFT JOIN nodes n ON n.id = j.node_id WHERE j.state = 'RUNNING' \
         ORDER BY j.started_at LIMIT 100",
    )
    .fetch_all(pool)
    .await
}

#[derive(Default)]
pub struct Totals {
    pub pending: i64,
    pub running: i64,
    pub retrying: i64,
    pub done: i64,
    pub dead: i64,
    pub canceled: i64,
    pub today_created: i64,
    pub today_done: i64,
    pub today_failed: i64,
    pub today_dead: i64,
}

pub async fn totals(pool: &PgPool) -> Result<Totals, sqlx::Error> {
    let by_state: Vec<(String, i64)> =
        sqlx::query_as("SELECT state, count(*) FROM jobs GROUP BY state")
            .fetch_all(pool)
            .await?;
    let (c, d, f, x): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT COALESCE(sum(created),0)::bigint, COALESCE(sum(done),0)::bigint, COALESCE(sum(failed),0)::bigint, COALESCE(sum(dead),0)::bigint \
         FROM job_counters WHERE day = current_date",
    )
    .fetch_one(pool)
    .await?;
    let mut t = Totals {
        today_created: c,
        today_done: d,
        today_failed: f,
        today_dead: x,
        ..Totals::default()
    };
    for (state, n) in by_state {
        match state.as_str() {
            "PENDING" => t.pending = n,
            "RUNNING" => t.running = n,
            "RETRYING" => t.retrying = n,
            "DONE" => t.done = n,
            "DEAD" => t.dead = n,
            "CANCELED" => t.canceled = n,
            _ => {}
        }
    }
    Ok(t)
}

#[derive(sqlx::FromRow)]
pub struct QueueRow {
    pub job_type: String,
    pub pending: i64,
    pub running: i64,
    pub retrying: i64,
}

pub async fn queues(pool: &PgPool) -> Result<Vec<QueueRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT job_type, count(*) FILTER (WHERE state = 'PENDING') AS pending, \
                count(*) FILTER (WHERE state = 'RUNNING') AS running, \
                count(*) FILTER (WHERE state = 'RETRYING') AS retrying \
         FROM jobs WHERE state IN ('PENDING','RUNNING','RETRYING') GROUP BY job_type ORDER BY job_type",
    )
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow)]
pub struct JobRow {
    pub id: Uuid,
    pub app: String,
    pub job_type: String,
    pub state: String,
    pub attempt: i32,
    pub max_attempts: i32,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub age: i64,
}

impl JobRow {
    pub fn age(&self) -> String {
        ago(self.age)
    }
    pub fn error(&self) -> String {
        match (&self.error_code, &self.error_message) {
            (Some(c), Some(m)) => format!("{c}: {}", m.chars().take(160).collect::<String>()),
            (Some(c), None) => c.clone(),
            _ => String::new(),
        }
    }
}

pub const STATES: [&str; 6] = ["PENDING", "RUNNING", "RETRYING", "DONE", "DEAD", "CANCELED"];

pub async fn jobs(pool: &PgPool, state: Option<&str>) -> Result<Vec<JobRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT j.id, a.name AS app, j.job_type, j.state, j.attempt, j.max_attempts, j.error_code, j.error_message, \
                EXTRACT(EPOCH FROM now() - j.created_at)::bigint AS age \
         FROM jobs j JOIN apps a ON a.id = j.app_id WHERE ($1::text IS NULL OR j.state = $1) \
         ORDER BY j.created_at DESC, j.id DESC LIMIT 50",
    )
    .bind(state)
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow)]
pub struct DeadRow {
    pub job_id: Uuid,
    pub app: String,
    pub job_type: String,
    pub attempt: i32,
    pub last_error: String,
    pub age: i64,
}

impl DeadRow {
    pub fn age(&self) -> String {
        ago(self.age)
    }
    pub fn error(&self) -> String {
        self.last_error.chars().take(200).collect()
    }
}

pub async fn dead(pool: &PgPool) -> Result<Vec<DeadRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT d.job_id, a.name AS app, j.job_type, j.attempt, d.last_error, \
                EXTRACT(EPOCH FROM now() - d.died_at)::bigint AS age \
         FROM dead_letters d JOIN jobs j ON j.id = d.job_id JOIN apps a ON a.id = j.app_id \
         WHERE j.state = 'DEAD' AND d.discarded_at IS NULL ORDER BY d.died_at DESC LIMIT 100",
    )
    .fetch_all(pool)
    .await
}

#[derive(sqlx::FromRow)]
pub struct Health {
    /// Seconds the oldest expired lease has waited for the reaper. 0 when none.
    pub reaper_lag: i64,
    pub webhook_pending: i64,
    pub webhook_failed: i64,
    pub oldest_pending: i64,
}

pub async fn health(pool: &PgPool) -> Result<Health, sqlx::Error> {
    sqlx::query_as(
        "SELECT COALESCE((SELECT EXTRACT(EPOCH FROM now() - min(lease_expires_at))::bigint FROM jobs \
                          WHERE state = 'RUNNING' AND lease_expires_at < now()), 0) AS reaper_lag, \
                (SELECT count(*) FROM webhook_outbox WHERE state = 'pending') AS webhook_pending, \
                (SELECT count(*) FROM webhook_outbox WHERE state = 'failed') AS webhook_failed, \
                COALESCE((SELECT EXTRACT(EPOCH FROM now() - min(run_at))::bigint FROM jobs \
                          WHERE state IN ('PENDING','RETRYING') AND run_at <= now()), 0) AS oldest_pending",
    )
    .fetch_one(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::ago;

    #[test]
    fn ages() {
        assert_eq!(ago(-5), "0s");
        assert_eq!(ago(59), "59s");
        assert_eq!(ago(60), "1m");
        assert_eq!(ago(7200), "2h");
        assert_eq!(ago(200_000), "2d");
    }
}

#[derive(sqlx::FromRow)]
pub struct OsRunRow {
    pub id: Uuid,
    pub node: String,
    pub state: String,
    pub packages: i32,
    pub approved: i32,
    pub age: i64,
    pub in_state: i64,
    pub log_tail: Option<String>,
}

impl OsRunRow {
    pub fn age(&self) -> String {
        ago(self.age)
    }
    pub fn in_state(&self) -> String {
        ago(self.in_state)
    }
    /// Last line only; the full log is in the API.
    pub fn log(&self) -> String {
        self.log_tail
            .as_deref()
            .and_then(|l| l.lines().rev().find(|x| !x.trim().is_empty()))
            .unwrap_or("")
            .chars()
            .take(120)
            .collect()
    }
}

/// Open runs first, then the 20 newest finished ones.
pub async fn os_runs(pool: &PgPool) -> Result<Vec<OsRunRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT r.id, n.name AS node, r.state, jsonb_array_length(r.packages)::int AS packages, \
                jsonb_array_length(r.approved_packages)::int AS approved, \
                EXTRACT(EPOCH FROM now() - r.created_at)::bigint AS age, \
                EXTRACT(EPOCH FROM now() - r.state_since)::bigint AS in_state, r.log_tail \
         FROM os_update_runs r JOIN nodes n ON n.id = r.node_id \
         ORDER BY (r.state IN ('DONE','FAILED')), r.created_at DESC LIMIT 20",
    )
    .fetch_all(pool)
    .await
}

pub struct SchedRow {
    pub name: String,
    pub mode: String,
    pub tz: String,
    pub windows: usize,
    pub state: &'static str,
    /// What happens next, in words.
    pub note: String,
}

pub async fn schedules(pool: &PgPool) -> Result<Vec<SchedRow>, sqlx::Error> {
    use hiver_core::schedule::State;
    let nodes: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, name FROM nodes WHERE revoked_at IS NULL ORDER BY name")
            .fetch_all(pool)
            .await?;
    let now = crate::schedule::now_unix(pool).await?;
    let mut out = Vec::new();
    for (id, name) in nodes {
        let Some(spec) = crate::schedule::load_spec(pool, id).await? else {
            continue;
        };
        let st = hiver_core::schedule::evaluate(&spec, now).unwrap_or(State::Paused);
        let when = |t: i64| format!("in {}", ago(t - now));
        let note = match st {
            State::Open { ends_at } if !spec.windows.is_empty() => {
                format!("closes {}", when(ends_at))
            }
            State::Closed { next_open: Some(t) } => format!("opens {}", when(t)),
            State::Forced { until: Some(t) } => format!("forced until {}", when(t)),
            State::Forced { until: None } => "forced until further notice".into(),
            _ => String::new(),
        };
        out.push(SchedRow {
            name,
            mode: spec.mode.as_str().into(),
            tz: spec.tz,
            windows: spec.windows.len(),
            state: st.name(),
            note,
        });
    }
    Ok(out)
}
