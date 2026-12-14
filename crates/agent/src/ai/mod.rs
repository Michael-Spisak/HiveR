//! AI runtime: keeps the models the server placed on this node loaded, and answers requests from the node socket.

pub mod llama;
pub mod store;
pub mod ws;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use futures_util::StreamExt;
use hiver_core::api::ai::{AgentFrame, CHAT_PATH, EMBED_PATH, ModelStatus, PlacementSpec};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use llama::Llama;
use store::Store;

const MAX_INFLIGHT: usize = 8;
/// Frames stay under the socket's 1 MiB cap.
const PIECE: usize = 512 * 1024;
const MAX_REPLY: usize = 4 * 1024 * 1024;

struct Entry {
    spec: PlacementSpec,
    state: &'static str,
    error: Option<String>,
    conn: Option<(u16, String)>,
    cancel: CancellationToken,
}

pub struct Manager {
    store: Store,
    llama_bin: String,
    ready_secs: u64,
    models: Mutex<HashMap<String, Entry>>,
    requests: Mutex<HashMap<Uuid, CancellationToken>>,
    loaded: watch::Sender<Vec<String>>,
    slots: Semaphore,
    /// Outside the work window: keep nothing loaded.
    off: std::sync::atomic::AtomicBool,
    last_want: Mutex<Vec<PlacementSpec>>,
    http: reqwest::Client,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Manager {
    pub fn new(models_dir: PathBuf, hosts: Vec<String>, llama_bin: String) -> Arc<Self> {
        Arc::new(Self {
            store: Store::new(models_dir, hosts),
            llama_bin,
            ready_secs: 180,
            models: Mutex::new(HashMap::new()),
            requests: Mutex::new(HashMap::new()),
            loaded: watch::channel(vec![]).0,
            slots: Semaphore::new(MAX_INFLIGHT),
            off: std::sync::atomic::AtomicBool::new(false),
            last_want: Mutex::new(vec![]),
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .build()
                .unwrap_or_default(),
        })
    }

    pub fn subscribe_loaded(&self) -> watch::Receiver<Vec<String>> {
        self.loaded.subscribe()
    }

    pub fn statuses(&self) -> Vec<ModelStatus> {
        let g = lock(&self.models);
        let mut v: Vec<_> = g
            .iter()
            .map(|(n, e)| ModelStatus {
                name: n.clone(),
                state: e.state.into(),
                error: e.error.clone(),
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    fn publish(&self) {
        let mut names: Vec<String> = lock(&self.models)
            .iter()
            .filter(|(_, e)| e.conn.is_some())
            .map(|(n, _)| n.clone())
            .collect();
        names.sort();
        self.loaded.send_replace(names);
    }

    fn set(
        &self,
        name: &str,
        cancel: &CancellationToken,
        state: &'static str,
        error: Option<String>,
        conn: Option<(u16, String)>,
    ) {
        if cancel.is_cancelled() {
            return; // replaced or removed: the new owner does the bookkeeping
        }
        if let Some(e) = lock(&self.models).get_mut(name) {
            e.state = state;
            e.error = error;
            e.conn = conn;
        }
        self.publish();
    }

    /// Bring the node to the desired set. A model that failed stays failed until its spec changes or an admin removes the placement.
    pub fn reconcile(self: &Arc<Self>, want: &[PlacementSpec]) {
        *lock(&self.last_want) = want.to_vec();
        self.apply(want);
    }

    /// Window closed: unload everything. Open again: bring the wanted set back.
    pub fn set_off(self: &Arc<Self>, off: bool) {
        if self.off.swap(off, std::sync::atomic::Ordering::SeqCst) != off {
            let want = lock(&self.last_want).clone();
            self.apply(&want);
        }
    }

    fn apply(self: &Arc<Self>, want: &[PlacementSpec]) {
        let want = if self.off.load(std::sync::atomic::Ordering::SeqCst) {
            &[][..]
        } else {
            want
        };
        let mut start = vec![];
        {
            let mut g = lock(&self.models);
            let gone: Vec<String> = g
                .keys()
                .filter(|n| !want.iter().any(|w| &w.name == *n))
                .cloned()
                .collect();
            for n in gone {
                if let Some(e) = g.remove(&n) {
                    e.cancel.cancel();
                }
            }
            for w in want {
                if g.get(&w.name).is_some_and(|e| e.spec == *w) {
                    continue;
                }
                if let Some(old) = g.remove(&w.name) {
                    old.cancel.cancel();
                }
                let cancel = CancellationToken::new();
                g.insert(
                    w.name.clone(),
                    Entry {
                        spec: w.clone(),
                        state: "downloading",
                        error: None,
                        conn: None,
                        cancel: cancel.clone(),
                    },
                );
                start.push((w.clone(), cancel));
            }
        }
        self.publish();
        for (spec, cancel) in start {
            tokio::spawn(self.clone().run_model(spec, cancel));
        }
    }

    async fn run_model(self: Arc<Self>, spec: PlacementSpec, cancel: CancellationToken) {
        let name = spec.name.clone();
        let fail = |why: String| {
            tracing::error!(model = %name, error = %why, "model failed");
            self.set(&name, &cancel, "error", Some(why), None);
        };
        let file = tokio::select! {
            r = self.store.ensure(&spec.file_url, &spec.sha256, spec.size_bytes) => match r { Ok(f) => f, Err(e) => return fail(e.to_string()) },
            () = cancel.cancelled() => return,
        };
        self.set(&name, &cancel, "loading", None, None);
        let started = tokio::select! {
            r = Llama::start(&self.llama_bin, &file, spec.ctx_size, spec.gpu_layers, spec.kind == "embed", self.ready_secs) => r,
            () = cancel.cancelled() => return,
        };
        let mut llama = match started {
            Ok(l) => l,
            Err(e) => return fail(e.to_string()),
        };
        self.set(
            &name,
            &cancel,
            "loaded",
            None,
            Some((llama.port, llama.key.clone())),
        );
        tracing::info!(model = %name, port = llama.port, "model loaded");
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                () = cancel.cancelled() => return, // llama dropped here: child killed
                _ = tick.tick() => if !llama.alive() { return fail("llama-server exited".into()) },
            }
        }
    }

    pub fn cancel_request(&self, req_id: Uuid) {
        if let Some(t) = lock(&self.requests).get(&req_id) {
            t.cancel();
        }
    }

    /// Answer one request from the server. Always ends with `ai.end` or `ai.error`.
    pub async fn handle(
        self: Arc<Self>,
        req_id: Uuid,
        path: String,
        body: serde_json::Value,
        stream: bool,
        out: mpsc::Sender<AgentFrame>,
    ) {
        let cancel = CancellationToken::new();
        lock(&self.requests).insert(req_id, cancel.clone());
        let r = tokio::select! {
            r = self.proxy(&path, &body, stream, req_id, &out) => r,
            () = cancel.cancelled() => Err("cancelled".to_owned()),
        };
        lock(&self.requests).remove(&req_id);
        let last = match r {
            Ok(()) => AgentFrame::AiEnd { req_id },
            Err(code) => AgentFrame::AiError { req_id, code },
        };
        let _ = out.send(last).await;
    }

    async fn proxy(
        &self,
        path: &str,
        body: &serde_json::Value,
        stream: bool,
        req_id: Uuid,
        out: &mpsc::Sender<AgentFrame>,
    ) -> Result<(), String> {
        // The server is not trusted to pick paths: only these two reach llama-server.
        if path != CHAT_PATH && path != EMBED_PATH {
            return Err("bad_path".into());
        }
        let model = body
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or_default();
        let (port, key) = lock(&self.models)
            .get(model)
            .and_then(|e| e.conn.clone())
            .ok_or("model_not_loaded")?;
        let _slot = self.slots.try_acquire().map_err(|_| "busy".to_owned())?;
        let resp = self
            .http
            .post(format!("http://127.0.0.1:{port}{path}"))
            .bearer_auth(key)
            .timeout(Duration::from_secs(600))
            .json(body)
            .send()
            .await
            .map_err(|_| "upstream".to_owned())?;
        if !resp.status().is_success() {
            return Err("upstream".into());
        }
        let send = |data: String| async move {
            out.send(AgentFrame::AiChunk { req_id, data })
                .await
                .map_err(|_| "gone".to_owned())
        };
        if !stream {
            let bytes = resp.bytes().await.map_err(|_| "upstream".to_owned())?;
            if bytes.len() > MAX_REPLY {
                return Err("too_big".into());
            }
            let text = String::from_utf8(bytes.to_vec()).map_err(|_| "upstream".to_owned())?;
            let mut rest = text.as_str();
            while !rest.is_empty() {
                let mut cut = rest.len().min(PIECE);
                while !rest.is_char_boundary(cut) {
                    cut -= 1;
                }
                let (a, b) = rest.split_at(cut);
                send(a.to_owned()).await?;
                rest = b;
            }
            return Ok(());
        }
        // Server-sent events from llama-server: forward each `data:` payload.
        let mut buf: Vec<u8> = vec![];
        let mut body = resp.bytes_stream();
        while let Some(chunk) = body.next().await {
            buf.extend_from_slice(&chunk.map_err(|_| "upstream".to_owned())?);
            if buf.len() > PIECE * 2 {
                return Err("too_big".into());
            }
            while let Some(i) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=i).collect();
                let line = String::from_utf8_lossy(&line);
                if let Some(d) = line.trim_end().strip_prefix("data:") {
                    let d = d.trim_start();
                    if d != "[DONE]" && !d.is_empty() {
                        send(d.to_owned()).await?;
                    }
                }
            }
        }
        Ok(())
    }
}
