//! The node's outbound socket to the server. Reconnects with jittered backoff.

use std::{sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use hiver_core::{
    api::ai::{AgentFrame, ServerFrame},
    backoff,
};
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

use super::Manager;
use crate::client::Client;

/// The server pings every 20 s. Silence for this long means the path is dead.
const SILENCE: Duration = Duration::from_secs(60);

pub async fn run(m: Arc<Manager>, client: Client, shutdown: CancellationToken) {
    let mut fails = 0u32;
    loop {
        let ran_ok = tokio::select! {
            r = session(&m, &client) => r,
            () = shutdown.cancelled() => return,
        };
        fails = if ran_ok { 0 } else { fails + 1 };
        let wait = if fails == 0 {
            Duration::from_secs(1)
        } else {
            Duration::from_secs_f64(backoff::delay_secs_random(fails.min(6), 1, 60))
        };
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = shutdown.cancelled() => return,
        }
    }
}

/// One connection. Returns true if it was up (so the next try is quick).
async fn session(m: &Arc<Manager>, client: &Client) -> bool {
    let req = match client.ws_request() {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "bad socket request");
            return false;
        }
    };
    let ws = match connect_async(req).await {
        Ok((ws, _)) => ws,
        Err(e) => {
            tracing::warn!(error = %e, "node socket connect failed");
            return false;
        }
    };
    tracing::info!("node socket up");
    let (mut tx, mut rx) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<AgentFrame>(32);
    let mut loaded = m.subscribe_loaded();
    loaded.mark_changed(); // announce on connect
    loop {
        tokio::select! {
            changed = loaded.changed() => {
                if changed.is_err() { return true }
                let f = AgentFrame::Models { loaded: loaded.borrow_and_update().clone() };
                if send(&mut tx, &f).await.is_err() { return true }
            }
            Some(f) = out_rx.recv() => if send(&mut tx, &f).await.is_err() { return true },
            msg = tokio::time::timeout(SILENCE, rx.next()) => {
                let Ok(Some(Ok(msg))) = msg else { return true };
                match msg {
                    Message::Text(t) => match serde_json::from_str::<ServerFrame>(&t) {
                        Ok(ServerFrame::AiRequest { req_id, path, body, stream }) => {
                            tokio::spawn(m.clone().handle(req_id, path, body, stream, out_tx.clone()));
                        }
                        Ok(ServerFrame::AiCancel { req_id }) => m.cancel_request(req_id),
                        Err(_) => return true,
                    },
                    Message::Close(_) => return true,
                    _ => {} // pings are answered by the library
                }
            }
        }
    }
}

async fn send<S>(tx: &mut S, f: &AgentFrame) -> Result<(), ()>
where
    S: futures_util::Sink<Message> + Unpin,
{
    let text = serde_json::to_string(f).map_err(|_| ())?;
    tx.send(Message::text(text)).await.map_err(|_| ())
}
