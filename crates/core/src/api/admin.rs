//! Admin messages under `/v1/admin`.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateApp {
    pub name: String,
    /// Client id of the app's Cloudflare Access service token.
    pub access_client_id: String,
    #[serde(default)]
    pub allowed_job_types: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PatchApp {
    pub allowed_job_types: Option<Vec<String>>,
    pub webhook_url: Option<String>,
    pub max_queued: Option<i32>,
    pub max_jobs_per_day: Option<i32>,
    pub max_attempts_cap: Option<i32>,
    pub rate_per_sec: Option<i32>,
    pub enabled: Option<bool>,
    pub ai_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppView {
    pub id: Uuid,
    pub name: String,
    pub access_client_id: String,
    pub allowed_job_types: Vec<String>,
    pub webhook_url: Option<String>,
    pub max_queued: i32,
    pub max_jobs_per_day: i32,
    pub max_attempts_cap: i32,
    pub rate_per_sec: i32,
    pub enabled: bool,
    pub ai_enabled: bool,
}

/// Shown once. The server stores only the hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyCreated {
    pub key_id: Uuid,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretCreated {
    pub secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateNode {
    pub name: String,
    pub access_client_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeView {
    pub id: Uuid,
    pub name: String,
    pub access_client_id: String,
    pub os: Option<String>,
    pub agent_version: Option<String>,
    pub enabled: bool,
    pub revoked: bool,
    pub last_seen_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeCreated {
    pub node: NodeView,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PatchJobType {
    pub image: Option<String>,
    pub timeout_secs: Option<i32>,
    pub mem_mb: Option<i32>,
    pub cpu_millis: Option<i32>,
    pub max_concurrency: Option<i32>,
    pub max_attempts: Option<i32>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditView {
    pub id: i64,
    pub ts: String,
    pub actor_type: String,
    pub actor_id: String,
    pub action: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub details: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateModel {
    pub name: String,
    pub kind: String,
    pub file_url: String,
    pub sha256: String,
    pub size_bytes: i64,
    pub n_layers: i32,
    pub kv_bytes_per_token: i64,
    #[serde(default)]
    pub default_ctx: Option<i32>,
    #[serde(default)]
    pub compute_buffer_mb: Option<i32>,
    pub license: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelView {
    pub id: Uuid,
    pub name: String,
    pub kind: String,
    pub file_url: String,
    pub sha256: String,
    pub size_bytes: i64,
    pub n_layers: i32,
    pub default_ctx: i32,
    pub license: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePlacement {
    pub model_id: Uuid,
    pub node_id: Uuid,
    #[serde(default)]
    pub ctx_size: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlacementView {
    pub id: Uuid,
    pub model: String,
    pub node: String,
    pub ctx_size: i32,
    pub gpu_layers: i32,
    pub state: String,
    pub fit_verdict: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PatchNode {
    /// Free VRAM in MiB. The agent does not detect GPUs yet, so an admin sets it.
    pub vram_mb: Option<i32>,
    pub enabled: Option<bool>,
}
