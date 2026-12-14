//! Server side of schedules: load a node's spec and decide with the database clock.

use std::collections::HashSet;

use hiver_core::schedule::{self, Mode, Spec, State, Window};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(sqlx::FromRow)]
struct NodeSched {
    mode: String,
    mode_until: Option<i64>,
    tz: String,
    draining: bool,
}

pub async fn now_unix(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT extract(epoch FROM now())::bigint")
        .fetch_one(pool)
        .await
}

pub async fn load_spec(pool: &PgPool, node_id: Uuid) -> Result<Option<Spec>, sqlx::Error> {
    let n: Option<NodeSched> = sqlx::query_as(
        "SELECT mode, extract(epoch FROM mode_until)::bigint AS mode_until, tz, draining FROM nodes WHERE id = $1",
    )
    .bind(node_id)
    .fetch_optional(pool)
    .await?;
    let Some(n) = n else { return Ok(None) };
    let rows: Vec<(i16, i16, i16)> =
        sqlx::query_as("SELECT weekday, start_min, end_min FROM schedule_windows WHERE node_id = $1 ORDER BY weekday, start_min")
            .bind(node_id)
            .fetch_all(pool)
            .await?;
    let windows = rows
        .into_iter()
        .filter_map(|(d, s, e)| {
            Some(Window {
                weekday: u8::try_from(d).ok()?,
                start_min: u16::try_from(s).ok()?,
                end_min: u16::try_from(e).ok()?,
            })
        })
        .collect();
    Ok(Some(Spec {
        mode: Mode::parse(&n.mode).unwrap_or(Mode::Paused),
        mode_until: n.mode_until,
        tz: n.tz,
        windows,
        draining: n.draining,
    }))
}

/// Current state. A stored zone or window that cannot be evaluated fails closed.
pub async fn state_of(pool: &PgPool, spec: &Spec) -> Result<State, sqlx::Error> {
    let now = now_unix(pool).await?;
    Ok(schedule::evaluate(spec, now).unwrap_or(State::Paused))
}

pub async fn gate(pool: &PgPool, node_id: Uuid) -> Result<Option<State>, sqlx::Error> {
    match load_spec(pool, node_id).await? {
        Some(spec) => Ok(Some(state_of(pool, &spec).await?)),
        None => Ok(None),
    }
}

/// Nodes that may take work right now.
pub async fn open_nodes(pool: &PgPool) -> Result<HashSet<Uuid>, sqlx::Error> {
    let ids: Vec<(Uuid,)> =
        sqlx::query_as("SELECT id FROM nodes WHERE revoked_at IS NULL AND enabled")
            .fetch_all(pool)
            .await?;
    let mut out = HashSet::new();
    for (id,) in ids {
        if gate(pool, id).await?.is_some_and(|s| s.allows_work()) {
            out.insert(id);
        }
    }
    Ok(out)
}
