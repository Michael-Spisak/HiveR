//! Runs admin commands that arrive in the heartbeat response. Each command id runs once; the result is acked.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use hiver_core::api::cmd::{Command, CommandKind};
use serde_json::json;
use uuid::Uuid;

use crate::{client::Client, os::OsOps, updater};

pub struct Executor {
    pub client: Client,
    pub os: Arc<dyn OsOps>,
    /// Release public key built into this binary. `None` = self-update is off.
    pub pubkey: Option<[u8; 32]>,
    pub version: String,
    pub exe: PathBuf,
    /// True when no job is running here.
    pub idle: Box<dyn Fn() -> bool + Send + Sync>,
    /// While set, the claim loop takes no new work (an update is waiting for the node to go idle).
    pub hold_claims: Arc<AtomicBool>,
    /// Called after a new binary is in place. The real agent exits so systemd starts the new one.
    pub restart: Box<dyn Fn() + Send + Sync>,
    seen: Mutex<HashSet<Uuid>>,
}

impl Executor {
    // shortcut: 8 plain inputs, no builder; when a ninth appears, group them in a struct.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: Client,
        os: Arc<dyn OsOps>,
        pubkey: Option<[u8; 32]>,
        version: String,
        exe: PathBuf,
        idle: Box<dyn Fn() -> bool + Send + Sync>,
        hold_claims: Arc<AtomicBool>,
        restart: Box<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            client,
            os,
            pubkey,
            version,
            exe,
            idle,
            hold_claims,
            restart,
            seen: Mutex::new(HashSet::new()),
        })
    }

    /// Start every command not already running. Unknown ones are ignored (the server may be newer).
    pub fn handle(self: &Arc<Self>, cmds: Vec<Command>) {
        for c in cmds {
            if !self
                .seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(c.id)
            {
                continue;
            }
            let me = self.clone();
            tokio::spawn(async move { me.run(c).await });
        }
    }

    async fn finish(&self, id: Uuid, result: Result<serde_json::Value, String>) {
        let (state, body) = match result {
            Ok(v) => ("acked", v),
            Err(e) => ("failed", json!({ "log_tail": e })),
        };
        if let Err(e) = self.client.ack(id, state, Some(body)).await {
            tracing::warn!(command = %id, error = %e, "ack failed");
            // Let the next heartbeat deliver it again, except for a reboot (it would run twice).
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        }
    }

    async fn run(self: Arc<Self>, c: Command) {
        match c.kind {
            CommandKind::OsCheck => {
                let r = self.os.list_updates().await.map(|r| json!(r));
                self.finish(c.id, r).await;
            }
            CommandKind::OsInstall { packages } => {
                let r = self.os.install(&packages).await.map(|r| json!(r));
                self.finish(c.id, r).await;
            }
            CommandKind::Reboot => {
                // Ack first: after the reboot there is nobody left to do it. Then reboot.
                self.finish(c.id, Ok(json!({}))).await;
                if let Err(e) = self.os.reboot().await {
                    tracing::error!(error = %e, "reboot failed");
                }
            }
            CommandKind::AgentUpdate => self.agent_update(c.id).await,
        }
    }

    async fn agent_update(&self, id: Uuid) {
        let Some(key) = self.pubkey else {
            return self
                .finish(
                    id,
                    Err("this agent has no release key built in; self-update is off".into()),
                )
                .await;
        };
        // Stop taking work and wait until the node is idle, so no job is cut off by the restart.
        self.hold_claims.store(true, Ordering::SeqCst);
        let t = std::time::Instant::now();
        while !(self.idle)() {
            if t.elapsed() > Duration::from_secs(600) {
                self.hold_claims.store(false, Ordering::SeqCst);
                return self
                    .finish(id, Err("node did not become idle in 10 minutes".into()))
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        match updater::update(&self.client, &key, &self.version, &self.exe).await {
            Ok(updater::Outcome::Replaced { version }) => {
                self.finish(id, Ok(json!({ "updated": true, "version": version })))
                    .await;
                (self.restart)();
            }
            Ok(updater::Outcome::Current) => {
                self.hold_claims.store(false, Ordering::SeqCst);
                self.finish(
                    id,
                    Ok(json!({ "updated": false, "reason": "already current" })),
                )
                .await;
            }
            Err(e) => {
                self.hold_claims.store(false, Ordering::SeqCst);
                self.finish(id, Err(e.to_string())).await;
            }
        }
    }
}
