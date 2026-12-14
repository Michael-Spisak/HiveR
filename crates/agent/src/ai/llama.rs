//! One `llama-server` child per model. Loopback port and API key are random and never leave the agent.

use std::{path::Path, process::Stdio, time::Duration};

use tokio::process::{Child, Command};

pub struct Llama {
    child: Child,
    pub port: u16,
    pub key: String,
}

#[derive(Debug, thiserror::Error)]
pub enum LlamaError {
    #[error("cannot start llama-server: {0}")]
    Spawn(String),
    #[error("llama-server exited: {0}")]
    Exited(String),
    #[error("llama-server not ready after {0}s")]
    NotReady(u64),
}

fn random_key() -> String {
    // Two v4 UUIDs: 244 random bits from the OS. Never logged, never sent anywhere but loopback.
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

async fn free_port() -> std::io::Result<u16> {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    Ok(l.local_addr()?.port())
}

impl Llama {
    /// Starts the child and waits until `/health` answers. Killed when dropped.
    pub async fn start(
        bin: &str,
        model: &Path,
        ctx: u32,
        gpu_layers: u32,
        embed: bool,
        ready_secs: u64,
    ) -> Result<Self, LlamaError> {
        let port = free_port()
            .await
            .map_err(|e| LlamaError::Spawn(e.to_string()))?;
        let key = random_key();
        let mut cmd = Command::new(bin);
        cmd.args([
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--api-key",
            &key,
            "-m",
        ])
        .arg(model)
        .args(["-c", &ctx.to_string(), "-ngl", &gpu_layers.to_string()]);
        if embed {
            // An embedding input must fit in one physical batch, which defaults to 512 tokens.
            let n = ctx.to_string();
            cmd.args(["--embedding", "-b", &n, "-ub", &n]);
        }
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| LlamaError::Spawn(e.to_string()))?;
        let mut me = Self { child, port, key };
        me.wait_ready(ready_secs).await?;
        Ok(me)
    }

    async fn wait_ready(&mut self, secs: u64) -> Result<(), LlamaError> {
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{}/health", self.port);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            if let Ok(Some(st)) = self.child.try_wait() {
                return Err(LlamaError::Exited(st.to_string()));
            }
            if http
                .get(&url)
                .bearer_auth(&self.key)
                .timeout(Duration::from_secs(2))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(LlamaError::NotReady(secs));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// True while the child runs.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}
