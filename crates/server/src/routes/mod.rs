pub mod admin;
pub mod admin_ai;
pub mod admin_os;
pub mod admin_sched;
pub mod admin_ui;
pub mod agent;
pub mod agent_cmd;
pub mod ai;
pub mod app;
pub mod session;
pub mod ws;

use axum::http::HeaderMap;
use hiver_core::api::app::{BlobView, ErrorView, JobView};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use crate::{
    error::ApiError,
    queue::{Job, OutputBlob},
};

pub fn fmt_ts(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_default()
}

/// The only fields an app may see. No node id, lease token, request hash or app id (OWASP API3).
pub fn job_view(j: &Job, blobs: &[OutputBlob]) -> JobView {
    let error = match (j.state.as_str(), &j.error_code) {
        ("RETRYING" | "DEAD" | "CANCELED", Some(code)) => Some(ErrorView {
            code: code.clone(),
            message: j.error_message.clone().unwrap_or_default(),
        }),
        _ => None,
    };
    JobView {
        id: j.id,
        job_type: j.job_type.clone(),
        state: j.state.clone(),
        attempt: j.attempt,
        max_attempts: j.max_attempts,
        created_at: fmt_ts(j.created_at),
        finished_at: j.finished_at.map(fmt_ts),
        result: j.result.clone(),
        output_blobs: blobs
            .iter()
            .filter(|b| b.job_id == j.id)
            .map(|b| BlobView {
                id: b.id,
                name: b.name.clone(),
                size: b.size_bytes,
                sha256: hex::encode(&b.sha256),
            })
            .collect(),
        error,
    }
}

pub fn lease_header(h: &HeaderMap) -> Result<Uuid, ApiError> {
    h.get("x-lease-token")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| ApiError::bad_request("X-Lease-Token header required"))
}

/// Parse `<unix_micros>_<uuid>`.
pub fn parse_cursor(s: &str) -> Option<(OffsetDateTime, Uuid)> {
    let (micros, id) = s.split_once('_')?;
    let t =
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros.parse::<i64>().ok()?) * 1000)
            .ok()?;
    Some((t, id.parse().ok()?))
}

pub fn make_cursor(j: &Job) -> String {
    format!(
        "{}_{}",
        i64::try_from(j.created_at.unix_timestamp_nanos() / 1000).unwrap_or(0),
        j.id
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trip() {
        let id = Uuid::new_v4();
        let t = OffsetDateTime::from_unix_timestamp_nanos(1_700_000_000_123_456_000).unwrap();
        let s = format!("{}_{id}", t.unix_timestamp_nanos() / 1000);
        assert_eq!(parse_cursor(&s), Some((t, id)));
        for bad in [
            "",
            "x",
            "1_x",
            "x_00000000-0000-0000-0000-000000000000",
            "99999999999999999999_a",
        ] {
            assert!(parse_cursor(bad).is_none(), "{bad}");
        }
    }
}
