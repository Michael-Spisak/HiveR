//! API errors as RFC 9457 `application/problem+json`.

use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::queue::QueueError;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub detail: String,
    pub retry_after: Option<u32>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status,
            code,
            detail: detail.into(),
            retry_after: None,
        }
    }
    pub fn retry_after(mut self, secs: u32) -> Self {
        self.retry_after = Some(secs);
        self
    }
    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request", detail)
    }
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "not found")
    }
    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid credentials",
        )
    }
}

impl From<QueueError> for ApiError {
    fn from(e: QueueError) -> Self {
        use QueueError::*;
        match e {
            NotFinished => Self::new(
                StatusCode::CONFLICT,
                "not_finished",
                "cancel the job or wait for it to finish",
            ),
            LeaseLost => Self::new(
                StatusCode::CONFLICT,
                "lease_lost",
                "lease is no longer valid",
            ),
            NotFound => Self::new(StatusCode::NOT_FOUND, "not_found", "not found"),
            InvalidInput(_) => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_input",
                e.to_string(),
            ),
            UnknownJobType => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown_job_type",
                e.to_string(),
            ),
            IdempotencyConflict => {
                Self::new(StatusCode::CONFLICT, "idempotency_conflict", e.to_string())
            }
            QueueFull | DailyCap => Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "limit_reached",
                e.to_string(),
            ),
            AppUnavailable => Self::new(StatusCode::FORBIDDEN, "app_unavailable", e.to_string()),
            Transition(_) => Self::new(
                StatusCode::CONFLICT,
                "invalid_state",
                "operation not allowed in the job's current state",
            ),
            CorruptState(_) | Db(_) => {
                // Never leak internals to the client.
                tracing::error!(error = %e, "internal error");
                Self::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "internal error",
                )
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "type": "about:blank",
            "title": self.status.canonical_reason().unwrap_or("error"),
            "status": self.status.as_u16(),
            "code": self.code,
            "detail": self.detail,
        });
        let mut res = (
            self.status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            Json(body),
        )
            .into_response();
        if let Some(s) = self.retry_after {
            res.headers_mut().insert(header::RETRY_AFTER, s.into());
        }
        res
    }
}
