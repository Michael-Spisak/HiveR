//! hiver-server: API, scheduler, dashboard backend.

use std::{sync::Arc, time::Duration};

use hiver_server::{
    app::{self, AppState},
    auth::{Auth, jwt::Verifier, limiter::RateLimiter},
    blobs::BlobStore,
    config::Config,
    crypto::Crypto,
    maintenance, queue, registry, webhook, webhook_http,
};
use sqlx::postgres::PgPoolOptions;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["node", "add", name] => return node_add(name).await,
        _ => return Err("usage: hiver-server [node add <name>]".into()),
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cfg = Config::from_env()?;
    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect(&cfg.database_url)
        .await?;
    sqlx::migrate!("../../migrations").run(&pool).await?;
    registry::sync(&pool).await?;

    let crypto = Arc::new(Crypto::new(&cfg.master_key));

    // Reaper: requeue jobs whose lease expired.
    let reaper_pool = pool.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tick.tick().await;
            match queue::reap_expired(&reaper_pool, 100).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(count = n, "reaped expired leases"),
                Err(e) => tracing::error!(error = %e, "reaper failed"),
            }
        }
    });

    // Webhook worker.
    let (wpool, wcrypto) = (pool.clone(), crypto.clone());
    tokio::spawn(async move {
        let sender = webhook_http::HttpSender::new(wpool.clone(), wcrypto);
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tick.tick().await;
            if let Err(e) = webhook::deliver_due(&wpool, &sender, 20).await {
                tracing::error!(error = %e, "webhook worker failed");
            }
        }
    });

    // Upkeep: retention purge and stuck OS runs.
    let blobs =
        Arc::new(BlobStore::new(cfg.blob_dir.clone(), cfg.blob_max_bytes, &cfg.master_key).await?);
    let (mpool, mblobs) = (pool.clone(), blobs.clone());
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        loop {
            tick.tick().await;
            match maintenance::expire_stuck_runs(&mpool).await {
                Ok(0) => {}
                Ok(n) => tracing::warn!(count = n, "failed stuck OS runs"),
                Err(e) => tracing::error!(error = %e, "stuck-run check failed"),
            }
            match maintenance::purge(&mpool, &mblobs).await {
                Ok(p) if p == maintenance::Purged::default() => {}
                Ok(p) => tracing::info!(?p, "retention purge"),
                Err(e) => tracing::error!(error = %e, "retention purge failed"),
            }
        }
    });

    let state = AppState {
        pool,
        auth: Arc::new(Auth {
            verifier: Verifier::remote(&cfg.sso_issuer)?,
            issuer: cfg.sso_issuer.clone(),
            client_id: cfg.sso_client_id.clone(),
            client_secret: cfg.sso_client_secret.clone(),
            public_url: cfg.public_url.clone(),
        }),
        limiter: Arc::new(RateLimiter::default()),
        blobs,
        crypto,
        lease_secs: cfg.lease_secs,
        hub: Default::default(),
        ui_login: cfg.ui_login,
        node_bundle: cfg.node_bundle.clone(),
        web_dir: cfg.web_dir.clone(),
    };
    if !cfg.ui_login {
        tracing::warn!(
            "dashboard login is OFF (HIVER_UI_AUTH=none): anyone on this machine is admin. Only local requests are accepted."
        );
    }
    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    tracing::info!(bind = %cfg.bind, lease_secs = cfg.lease_secs, "hiver-server listening");
    axum::serve(listener, app::router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

/// `hiver-server node add <name>`: needs only DATABASE_URL.
async fn node_add(name: &str) -> Result<(), Box<dyn std::error::Error>> {
    if !hiver_core::job::types::is_file_name(name) {
        return Err("node name: letters, digits and . _ - only".into());
    }
    let url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required")?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let token = hiver_server::routes::admin::add_node_from_shell(&pool, name)
        .await
        .map_err(|_| "could not add the node (is the name already used?)")?;
    println!("Node token for {name}. It is shown once; the installer asks for it:\n{token}");
    Ok(())
}
