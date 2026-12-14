//! Append-only audit log. Written in the same transaction as the action it records.

use sqlx::{Postgres, Transaction};

#[derive(Debug, Clone, Copy)]
pub enum ActorType {
    Admin,
    App,
    Node,
    System,
}

impl ActorType {
    const fn as_str(self) -> &'static str {
        match self {
            ActorType::Admin => "admin",
            ActorType::App => "app",
            ActorType::Node => "node",
            ActorType::System => "system",
        }
    }
}

pub struct Entry<'a> {
    pub actor: ActorType,
    pub actor_id: &'a str,
    pub action: &'a str,
    pub target: Option<(&'a str, &'a str)>,
    pub details: serde_json::Value,
}

pub async fn record(tx: &mut Transaction<'_, Postgres>, e: Entry<'_>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log (actor_type, actor_id, action, target_type, target_id, details) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(e.actor.as_str())
    .bind(e.actor_id)
    .bind(e.action)
    .bind(e.target.map(|t| t.0))
    .bind(e.target.map(|t| t.1))
    .bind(e.details)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
