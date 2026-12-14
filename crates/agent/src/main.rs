//! hiver-agent: runs on each node.

use std::time::Duration;

use hiver_agent::{ai, client::Client, config::Config, runner::Agent, sandbox::Sandbox};
use hiver_core::api::agent::RegisterRequest;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let mut cfg = Config::from_env()?;
    tokio::fs::create_dir_all(&cfg.work_dir).await?;
    let client = Client::new(
        &cfg.server_url,
        &cfg.access_client_id,
        &cfg.access_client_secret,
        &cfg.node_token,
    )?;

    // Register. The server sets heartbeat and lease, and tells us which job types it accepts.
    let reg = client
        .register(&RegisterRequest {
            agent_version: env!("CARGO_PKG_VERSION").into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            cpu_cores: std::thread::available_parallelism()
                .ok()
                .and_then(|n| i32::try_from(n.get()).ok()),
            job_types: cfg.job_types.clone(),
        })
        .await?;
    let sandbox = Sandbox::connect(&reg.node_id.to_string())?;
    cfg.heartbeat = Duration::from_secs(u64::from(reg.heartbeat_secs));
    cfg.lease = Duration::from_secs(u64::from(reg.lease_secs));
    cfg.job_types = reg.accepted_job_types;
    tracing::info!(node = %reg.node_id, types = ?cfg.job_types, lease_secs = reg.lease_secs, "hiver-agent starting");

    let shutdown = CancellationToken::new();
    let s = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("shutting down");
        s.cancel();
    });
    // AI is on only if the operator listed model hosts on this node.
    let ai = (!cfg.model_hosts.is_empty()).then(|| {
        let m = ai::Manager::new(
            cfg.models_dir.clone(),
            cfg.model_hosts.clone(),
            cfg.llama_bin.clone(),
        );
        tokio::spawn(ai::ws::run(m.clone(), client.clone(), shutdown.clone()));
        m
    });
    let (pubkey, exe) = (cfg.release_pubkey, std::env::current_exe()?);
    let exec_client = client.clone();
    let agent = Agent::new(cfg, client, sandbox, ai);
    let idle_of = agent.clone();
    agent.set_executor(hiver_agent::commands::Executor::new(
        exec_client,
        std::sync::Arc::from(hiver_agent::os::for_this_machine()),
        pubkey,
        env!("CARGO_PKG_VERSION").into(),
        exe,
        Box::new(move || idle_of.is_idle()),
        agent.hold_flag(),
        Box::new(|| {
            tracing::info!("new binary installed; exiting so the service manager starts it");
            std::process::exit(0);
        }),
    ));
    agent.clone().run(shutdown).await;
    if agent.revoked() {
        // 78 = EX_CONFIG. The systemd unit does not restart on it, so a revoked node stays down.
        std::process::exit(78);
    }
    Ok(())
}
