//! `/v1/ai/*`: sync chat and embeddings through the node socket. No queue, no fallback.

use std::time::Duration;

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderValue, StatusCode, header},
    response::Response,
    routing::post,
};
use futures_util::stream;
use hiver_core::api::ai::{CHAT_PATH, ChatRequest, EMBED_PATH, EmbedRequest, ServerFrame};
use serde_json::Value;

use crate::{
    ai_hub::{Piece, StartError, Ticket},
    app::AppState,
    auth::{AiAuth, AppIdentity},
    error::ApiError,
    extract::ApiJson,
};

const BODY_LIMIT: usize = 256 * 1024;
const APP_CAP: usize = 4;
/// Longest silence from the node before we give up (first token included).
const IDLE: Duration = Duration::from_secs(60);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/chat/completions", post(chat))
        .route("/embeddings", post(embed))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

async fn kind_of(st: &AppState, model: &str) -> Result<String, ApiError> {
    let r: Option<(String,)> =
        sqlx::query_as("SELECT kind FROM models WHERE name = $1 AND enabled")
            .bind(model)
            .fetch_optional(&st.pool)
            .await
            .map_err(|e| ApiError::from(crate::queue::QueueError::from(e)))?;
    r.map(|(k,)| k).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown_model",
            "model is not in the catalog",
        )
    })
}

async fn start(
    st: &AppState,
    app: &AppIdentity,
    model: &str,
    path: &'static str,
    body: Value,
    stream: bool,
) -> Result<Ticket, ApiError> {
    if !app.ai_enabled {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "ai_disabled",
            "AI is not enabled for this app",
        ));
    }
    let open = crate::schedule::open_nodes(&st.pool)
        .await
        .map_err(|e| ApiError::from(crate::queue::QueueError::from(e)))?;
    st.hub
        .start(app.app_id, APP_CAP, model, &open, |req_id| {
            ServerFrame::AiRequest {
                req_id,
                path: path.into(),
                body,
                stream,
            }
        })
        .map_err(|e| match e {
            StartError::NoNode => ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "no_node_for_model",
                "no node holds this model right now",
            )
            .retry_after(30),
            StartError::AppCap => ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "ai_concurrency",
                "too many AI requests in flight",
            )
            .retry_after(2),
        })
}

fn timeout() -> ApiError {
    ApiError::new(
        StatusCode::GATEWAY_TIMEOUT,
        "node_timeout",
        "node did not answer in time",
    )
}

fn node_err(code: &str) -> ApiError {
    match code {
        "node_gone" | "node_reconnected" => {
            ApiError::new(StatusCode::BAD_GATEWAY, "node_gone", "node went away")
        }
        _ => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "node_error",
            "node failed the request",
        ),
    }
}

async fn chat(
    State(st): State<AppState>,
    AiAuth(app): AiAuth,
    ApiJson(req): ApiJson<ChatRequest>,
) -> Result<Response, ApiError> {
    req.validate().map_err(ApiError::bad_request)?;
    if kind_of(&st, &req.model).await? != "chat" {
        return Err(ApiError::bad_request("model is not a chat model"));
    }
    let body = serde_json::to_value(&req).map_err(|_| ApiError::bad_request("bad body"))?;
    let t = start(&st, &app, &req.model, CHAT_PATH, body, req.stream).await?;
    if req.stream {
        Ok(sse(t).await?)
    } else {
        json(t).await
    }
}

async fn embed(
    State(st): State<AppState>,
    AiAuth(app): AiAuth,
    ApiJson(req): ApiJson<EmbedRequest>,
) -> Result<Response, ApiError> {
    req.validate().map_err(ApiError::bad_request)?;
    if kind_of(&st, &req.model).await? != "embed" {
        return Err(ApiError::bad_request("model is not an embedding model"));
    }
    let body = serde_json::to_value(&req).map_err(|_| ApiError::bad_request("bad body"))?;
    json(start(&st, &app, &req.model, EMBED_PATH, body, false).await?).await
}

/// Non-stream: the agent sends the whole JSON body in one chunk, then end.
async fn json(mut t: Ticket) -> Result<Response, ApiError> {
    let mut out = String::new();
    loop {
        match tokio::time::timeout(IDLE, t.rx.recv()).await {
            Err(_) => return Err(timeout()),
            Ok(None) => return Err(node_err("node_gone")),
            Ok(Some(Piece::Chunk(c))) => {
                if out.len() + c.len() > 4 * 1024 * 1024 {
                    return Err(node_err("too_big"));
                }
                out.push_str(&c);
            }
            Ok(Some(Piece::End)) => break,
            Ok(Some(Piece::Error(code))) => return Err(node_err(&code)),
        }
    }
    let v: Value = serde_json::from_str(&out).map_err(|_| node_err("bad_reply"))?;
    Ok(axum::response::IntoResponse::into_response(Json(v)))
}

/// Stream: wait for the first piece so a dead node still gives a clean status code, then pass pieces as SSE.
async fn sse(mut t: Ticket) -> Result<Response, ApiError> {
    let first = match tokio::time::timeout(IDLE, t.rx.recv()).await {
        Err(_) => return Err(timeout()),
        Ok(None) => return Err(node_err("node_gone")),
        Ok(Some(Piece::Error(c))) => return Err(node_err(&c)),
        Ok(Some(p)) => p,
    };
    let s = stream::unfold(
        (t, Some(first), false),
        |(mut t, pending, done)| async move {
            if done {
                return None;
            }
            let piece = match pending {
                Some(p) => p,
                None => match tokio::time::timeout(IDLE, t.rx.recv()).await {
                    Ok(Some(p)) => p,
                    Ok(None) => Piece::Error("node_gone".into()),
                    Err(_) => Piece::Error("node_timeout".into()),
                },
            };
            let (text, done) = match piece {
                Piece::Chunk(d) => (format!("data: {}\n\n", d.replace('\n', " ")), false),
                Piece::End => ("data: [DONE]\n\n".to_owned(), true),
                Piece::Error(c) => (
                    format!(
                        "event: error\ndata: {{\"error\":\"{}\"}}\n\n",
                        c.replace(['"', '\\', '\n'], "")
                    ),
                    true,
                ),
            };
            Some((
                Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(text)),
                (t, None, done),
            ))
        },
    );
    let mut res = Response::new(Body::from_stream(s));
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}
