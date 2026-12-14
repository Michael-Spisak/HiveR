//! Live agent sockets and in-flight AI requests. Memory only: a restart drops them, agents reconnect.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use hiver_core::api::ai::ServerFrame;
use tokio::sync::mpsc;
use uuid::Uuid;

/// What a request gets back from the agent.
#[derive(Debug)]
pub enum Piece {
    Chunk(String),
    End,
    Error(String),
}

struct NodeConn {
    conn: u64,
    tx: mpsc::Sender<ServerFrame>,
    loaded: Vec<String>,
    inflight: usize,
}

#[derive(Default)]
struct Inner {
    next_conn: u64,
    nodes: HashMap<Uuid, NodeConn>,
    pending: HashMap<Uuid, (Uuid, mpsc::Sender<Piece>)>, // req_id -> (node_id, reply)
    per_app: HashMap<Uuid, usize>,
}

#[derive(Clone, Default)]
pub struct Hub(Arc<Mutex<Inner>>);

#[derive(Debug, PartialEq, Eq)]
pub enum StartError {
    NoNode,
    AppCap,
}

/// Dropping it frees the app's slot and the request entry.
pub struct Ticket {
    hub: Hub,
    pub req_id: Uuid,
    app_id: Uuid,
    pub node_id: Uuid,
    pub rx: mpsc::Receiver<Piece>,
}

const REPLY_BUFFER: usize = 64;

impl Hub {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// New socket for a node. Replaces an older one: its requests fail.
    pub fn connect(&self, node_id: Uuid, tx: mpsc::Sender<ServerFrame>) -> u64 {
        let mut g = self.lock();
        g.next_conn += 1;
        let conn = g.next_conn;
        let old = g.nodes.insert(
            node_id,
            NodeConn {
                conn,
                tx,
                loaded: vec![],
                inflight: 0,
            },
        );
        if old.is_some() {
            Self::fail_node(&mut g, node_id, "node_reconnected");
        }
        conn
    }

    /// Only removes the entry if `conn` is still the current socket.
    pub fn disconnect(&self, node_id: Uuid, conn: u64) {
        let mut g = self.lock();
        if g.nodes.get(&node_id).is_some_and(|n| n.conn == conn) {
            g.nodes.remove(&node_id);
            Self::fail_node(&mut g, node_id, "node_gone");
        }
    }

    /// Kill the socket and fail its requests (token revoked).
    pub fn drop_node(&self, node_id: Uuid) {
        let mut g = self.lock();
        g.nodes.remove(&node_id);
        Self::fail_node(&mut g, node_id, "node_gone");
    }

    fn fail_node(g: &mut Inner, node_id: Uuid, code: &str) {
        let ids: Vec<Uuid> = g
            .pending
            .iter()
            .filter(|(_, (n, _))| *n == node_id)
            .map(|(r, _)| *r)
            .collect();
        for id in ids {
            if let Some((_, tx)) = g.pending.remove(&id) {
                let _ = tx.try_send(Piece::Error(code.to_owned()));
            }
        }
    }

    pub fn set_loaded(&self, node_id: Uuid, conn: u64, loaded: Vec<String>) {
        if let Some(n) = self
            .lock()
            .nodes
            .get_mut(&node_id)
            .filter(|n| n.conn == conn)
        {
            n.loaded = loaded;
        }
    }

    /// Route an agent frame to its request. Frames for unknown or foreign requests are ignored.
    pub fn deliver(&self, node_id: Uuid, req_id: Uuid, piece: Piece) {
        let mut g = self.lock();
        let Some((owner, tx)) = g.pending.get(&req_id) else {
            return;
        };
        if *owner != node_id {
            return;
        }
        let tx = tx.clone();
        let last = !matches!(piece, Piece::Chunk(_));
        if last {
            g.pending.remove(&req_id);
        }
        drop(g);
        // A slow reader loses the request instead of stalling the socket.
        if tx.try_send(piece).is_err() {
            self.lock().pending.remove(&req_id);
        }
    }

    pub fn nodes_with(&self, model: &str) -> usize {
        self.lock()
            .nodes
            .values()
            .filter(|n| n.loaded.iter().any(|m| m == model))
            .count()
    }

    /// Pick the connected node holding `model` with the fewest requests in flight and send the frame.
    pub fn start(
        &self,
        app_id: Uuid,
        app_cap: usize,
        model: &str,
        open: &std::collections::HashSet<Uuid>,
        make: impl FnOnce(Uuid) -> ServerFrame,
    ) -> Result<Ticket, StartError> {
        let mut g = self.lock();
        if g.per_app.get(&app_id).copied().unwrap_or(0) >= app_cap {
            return Err(StartError::AppCap);
        }
        let node_id = g
            .nodes
            .iter()
            .filter(|(id, n)| open.contains(id) && n.loaded.iter().any(|m| m == model))
            .min_by_key(|(_, n)| n.inflight)
            .map(|(id, _)| *id)
            .ok_or(StartError::NoNode)?;
        let req_id = Uuid::new_v4();
        let (tx, rx) = mpsc::channel(REPLY_BUFFER);
        let n = g.nodes.get_mut(&node_id).ok_or(StartError::NoNode)?;
        if n.tx.try_send(make(req_id)).is_err() {
            return Err(StartError::NoNode);
        }
        n.inflight += 1;
        g.pending.insert(req_id, (node_id, tx));
        *g.per_app.entry(app_id).or_default() += 1;
        drop(g);
        Ok(Ticket {
            hub: self.clone(),
            req_id,
            app_id,
            node_id,
            rx,
        })
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut g = self.hub.lock();
        // Still pending = the app left early or timed out. Tell the agent to stop.
        if g.pending.remove(&self.req_id).is_some()
            && let Some(n) = g.nodes.get(&self.node_id)
        {
            let _ = n.tx.try_send(ServerFrame::AiCancel {
                req_id: self.req_id,
            });
        }
        if let Some(c) = g.per_app.get_mut(&self.app_id) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                g.per_app.remove(&self.app_id);
            }
        }
        if let Some(n) = g.nodes.get_mut(&self.node_id) {
            n.inflight = n.inflight.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(r: Uuid) -> ServerFrame {
        ServerFrame::AiRequest {
            req_id: r,
            path: "/x".into(),
            body: serde_json::json!({}),
            stream: false,
        }
    }

    #[tokio::test]
    async fn routes_to_node_with_model_and_frees_slot() {
        let hub = Hub::default();
        let (app, node) = (Uuid::new_v4(), Uuid::new_v4());
        let open = std::collections::HashSet::from([node]);
        assert_eq!(
            hub.start(app, 2, "m", &open, frame).err(),
            Some(StartError::NoNode)
        );
        let (tx, mut srv_rx) = mpsc::channel(8);
        let c = hub.connect(node, tx);
        assert_eq!(
            hub.start(app, 2, "m", &open, frame).err(),
            Some(StartError::NoNode),
            "model not loaded yet"
        );
        hub.set_loaded(node, c, vec!["m".into()]);
        let mut t = hub.start(app, 2, "m", &open, frame).unwrap();
        assert!(matches!(
            srv_rx.recv().await,
            Some(ServerFrame::AiRequest { .. })
        ));
        hub.deliver(node, t.req_id, Piece::Chunk("a".into()));
        hub.deliver(Uuid::new_v4(), t.req_id, Piece::Chunk("forged".into()));
        hub.deliver(node, t.req_id, Piece::End);
        assert!(matches!(t.rx.recv().await, Some(Piece::Chunk(s)) if s == "a"));
        assert!(matches!(t.rx.recv().await, Some(Piece::End)));
        let t2 = hub.start(app, 2, "m", &open, frame).unwrap();
        assert_eq!(
            hub.start(app, 2, "m", &open, frame).err(),
            Some(StartError::AppCap)
        );
        drop(t);
        drop(t2);
        assert!(
            hub.start(app, 2, "m", &open, frame).is_ok(),
            "slots freed on drop"
        );
    }

    #[tokio::test]
    async fn disconnect_fails_inflight_and_stale_conn_is_ignored() {
        let hub = Hub::default();
        let (app, node) = (Uuid::new_v4(), Uuid::new_v4());
        let open = std::collections::HashSet::from([node]);
        let (tx, _rx) = mpsc::channel(8);
        let c1 = hub.connect(node, tx);
        hub.set_loaded(node, c1, vec!["m".into()]);
        let mut t = hub.start(app, 4, "m", &open, frame).unwrap();
        let (tx2, _rx2) = mpsc::channel(8);
        let c2 = hub.connect(node, tx2); // replaces
        assert!(matches!(t.rx.recv().await, Some(Piece::Error(e)) if e == "node_reconnected"));
        hub.disconnect(node, c1); // stale: must not remove the new socket
        hub.set_loaded(node, c2, vec!["m".into()]);
        assert_eq!(hub.nodes_with("m"), 1);
        hub.disconnect(node, c2);
        assert_eq!(hub.nodes_with("m"), 0);
    }
}
