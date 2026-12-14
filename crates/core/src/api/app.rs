//! App-facing messages under `/v1`. Requests deny unknown fields. Responses carry only what
//! an app needs (OWASP API3): no node ids, lease tokens or internal state.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateJobRequest {
    pub job_type: String,
    #[serde(default = "empty_object")]
    pub params: serde_json::Value,
    /// 0 to 9, default 5.
    #[serde(default)]
    pub priority: Option<i16>,
}

fn empty_object() -> serde_json::Value {
    serde_json::json!({})
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobView {
    pub id: Uuid,
    /// File name of a job output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub size: i64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorView {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobView {
    pub id: Uuid,
    pub job_type: String,
    pub state: String,
    pub attempt: i32,
    pub max_attempts: i32,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub result: Option<serde_json::Value>,
    pub output_blobs: Vec<BlobView>,
    pub error: Option<ErrorView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobList {
    pub jobs: Vec<JobView>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobTypeView {
    pub name: String,
    pub description: String,
    pub params_schema: serde_json::Value,
    pub timeout_secs: i32,
}
