//! Agent ↔ server messages under `/v1/agent`.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::job::FailKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterRequest {
    pub agent_version: String,
    pub os: String,
    pub arch: String,
    pub cpu_cores: Option<i32>,
    pub job_types: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterResponse {
    pub node_id: Uuid,
    pub heartbeat_secs: u32,
    pub lease_secs: u32,
    /// Job types the node asked for and the server knows. The rest are ignored.
    pub accepted_job_types: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputBlob {
    pub blob_id: Uuid,
    pub sha256: String,
    pub size: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlobCreated {
    pub id: Uuid,
    pub size: i64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRequest {
    pub free_slots: i32,
    pub job_types: Vec<String>,
    /// Long-poll time. The server caps it at 25 s.
    #[serde(default)]
    pub wait_secs: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimedJob {
    pub id: Uuid,
    pub job_type: String,
    pub params: serde_json::Value,
    pub attempt: i32,
    pub lease_token: Uuid,
    pub timeout_secs: i32,
    pub mem_mb: i32,
    pub cpu_millis: i32,
    /// Digest-pinned image. `None` for in-process handlers.
    pub image: Option<String>,
    #[serde(default)]
    pub inputs: Vec<InputBlob>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimResponse {
    pub jobs: Vec<ClaimedJob>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveJob {
    pub id: Uuid,
    pub lease_token: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatRequest {
    pub active_jobs: Vec<ActiveJob>,
    /// Host load, for the dashboard. Optional: old agents omit it.
    #[serde(default)]
    pub metrics: Option<NodeMetrics>,
    /// State of each model the agent is working on. Empty when AI is off.
    #[serde(default)]
    pub models: Vec<super::ai::ModelStatus>,
    /// The agent is outside its window or draining (shown on the dashboard).
    #[serde(default)]
    pub off_hours: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeMetrics {
    pub cpu_pct: f32,
    pub ram_total_mb: i32,
    pub ram_free_mb: i32,
    pub disk_free_mb: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatResponse {
    /// Leases that were extended.
    pub extended: Vec<Uuid>,
    /// Leases the server no longer honors. Kill these jobs and discard output.
    pub lost: Vec<Uuid>,
    /// Jobs an app asked to cancel.
    pub cancel: Vec<Uuid>,
    pub lease_secs: u32,
    /// Models this node should have loaded. Absent from the list = unload.
    #[serde(default)]
    pub placements: Vec<super::ai::PlacementSpec>,
    /// Work windows, mode and drain flag. The agent decides locally from this when the server is out of reach.
    #[serde(default)]
    pub schedule: Option<crate::schedule::Spec>,
    /// What the server's gate says right now: open | closed | paused | forced | draining.
    #[serde(default)]
    pub schedule_state: Option<String>,
    /// Admin commands not yet acknowledged. The agent executes each id once and acks it.
    #[serde(default)]
    pub commands: Vec<super::cmd::Command>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteRequest {
    pub lease_token: Uuid,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    /// Output blobs uploaded for this job. Must belong to it.
    #[serde(default)]
    pub output_blobs: Vec<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailRequest {
    pub lease_token: Uuid,
    pub kind: FailKind,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub message: String,
    pub retryable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailResponse {
    pub state: String,
}
