//! `GET /v1/agent/ws`: the node's one outbound socket. The server sends AI requests down it.

use std::time::Duration;

use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use hiver_core::api::ai::{AgentFrame, ServerFrame};
use tokio::{sync::mpsc, time::Instant};
use uuid::Uuid;

use crate::{ai_hub::Piece, app::AppState, auth::NodeAuth};

const MAX_FRAME: usize = 1024 * 1024;
const PING_EVERY: Duration = Duration::from_secs(20);
const DEAD_AFTER: Duration = Duration::from_secs(45);

pub async fn upgrade(
    State(st): State<AppState>,
    NodeAuth(node): NodeAuth,
    ws: WebSocketUpgrade,
) -> Response {
    ws.max_message_size(MAX_FRAME)
        .max_frame_size(MAX_FRAME)
        .on_upgrade(move |s| run(st, node.node_id, s))
}

async fn run(st: AppState, node_id: Uuid, mut sock: WebSocket) {
    let (tx, mut rx) = mpsc::channel::<ServerFrame>(32);
    let conn = st.hub.connect(node_id, tx);
    let mut ping = tokio::time::interval(PING_EVERY);
    let mut last_heard = Instant::now();
    loop {
        tokio::select! {
            out = rx.recv() => {
                let Some(f) = out else { break }; // hub dropped us: revoked or replaced
                let Ok(text) = serde_json::to_string(&f) else { continue };
                if sock.send(Message::Text(text.into())).await.is_err() { break }
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > DEAD_AFTER || sock.send(Message::Ping(Vec::new().into())).await.is_err() { break }
            }
            msg = sock.recv() => {
                let Some(Ok(msg)) = msg else { break };
                last_heard = Instant::now();
                match msg {
                    Message::Text(t) => {
                        // A bad frame closes the socket: the agent is broken or hostile.
                        let Ok(frame) = serde_json::from_str::<AgentFrame>(&t) else { break };
                        handle(&st, node_id, conn, frame).await;
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }
    st.hub.disconnect(node_id, conn);
}

async fn handle(st: &AppState, node_id: Uuid, conn: u64, frame: AgentFrame) {
    match frame {
        AgentFrame::Models { loaded } => {
            // Only models an admin placed on this node count.
            let allowed: Vec<(String,)> = sqlx::query_as(
                "SELECT m.name FROM model_placements p JOIN models m ON m.id = p.model_id WHERE p.node_id = $1 AND m.enabled",
            )
            .bind(node_id)
            .fetch_all(&st.pool)
            .await
            .unwrap_or_default();
            let ok = loaded
                .into_iter()
                .filter(|n| allowed.iter().any(|(a,)| a == n))
                .collect();
            st.hub.set_loaded(node_id, conn, ok);
        }
        AgentFrame::AiChunk { req_id, data } => st.hub.deliver(node_id, req_id, Piece::Chunk(data)),
        AgentFrame::AiEnd { req_id } => st.hub.deliver(node_id, req_id, Piece::End),
        AgentFrame::AiError { req_id, code } => st.hub.deliver(
            node_id,
            req_id,
            Piece::Error(code.chars().take(64).collect()),
        ),
    }
}
