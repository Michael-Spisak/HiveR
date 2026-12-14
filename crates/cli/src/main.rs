//! hiverctl: admin CLI over `/v1/admin`.
//!
//! Auth: an SSO service client with scope `hiver:admin`. Set `HIVERCTL_CLIENT_ID` and
//! `HIVERCTL_CLIENT_SECRET` (`HIVER_SSO_ISSUER` if not the default), or a ready `HIVERCTL_TOKEN`.
//! Secrets (API keys, node tokens, webhook secrets) are printed once. Store them at once.

use clap::{Parser, Subcommand};
use hiver_core::api::admin::{CreateApp, CreateNode, PatchApp};
use reqwest::Method;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(name = "hiverctl", version)]
struct Cli {
    /// Server base URL, e.g. https://hiver.example.com
    #[arg(long, env = "HIVER_URL")]
    url: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    #[command(subcommand)]
    App(AppCmd),
    #[command(subcommand)]
    Node(NodeCmd),
    #[command(subcommand)]
    Dlq(DlqCmd),
    #[command(subcommand)]
    Model(ModelCmd),
    #[command(subcommand)]
    Os(OsCmd),
    #[command(subcommand)]
    Release(ReleaseCmd),
    #[command(subcommand)]
    Placement(PlacementCmd),
    /// Show recent audit entries.
    Audit {
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
}

#[derive(Subcommand)]
enum AppCmd {
    List,
    Create {
        name: String,
        #[arg(long)]
        sso_client_id: String,
        #[arg(long = "job-type")]
        job_types: Vec<String>,
    },
    /// Set the webhook URL (https only).
    Webhook {
        id: String,
        url: String,
    },
    /// Allow only these job types.
    Allow {
        id: String,
        job_types: Vec<String>,
    },
    /// Allow or forbid /v1/ai/* for this app.
    Ai {
        id: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Make a new webhook signing secret. Shown once.
    NewWebhookSecret {
        id: String,
    },
}

#[derive(Subcommand)]
enum NodeCmd {
    List,
    Create {
        name: String,
    },
    RotateToken {
        id: String,
    },
    Revoke {
        id: String,
    },
    /// Show a node's schedule and its state now.
    Schedule {
        id: String,
    },
    /// Set time zone and windows: --window mon,22:00-24:00 (repeat; split past-midnight windows in two).
    SetSchedule {
        id: String,
        #[arg(long)]
        tz: String,
        #[arg(long = "window")]
        windows: Vec<String>,
    },
    /// auto = follow the windows, paused = never, forced = always. --until is unix seconds.
    Mode {
        id: String,
        #[arg(value_parser = ["auto", "paused", "forced"])]
        mode: String,
        #[arg(long)]
        until: Option<i64>,
    },
    /// No new work; running jobs get the agent's grace period, then go back to the queue.
    Drain {
        id: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Ask the node to update itself to the newest signed release.
    Update {
        id: String,
    },
    /// Tell the server how much VRAM the node has (the agent cannot detect it yet).
    Vram {
        id: String,
        mb: i32,
    },
}

#[derive(Subcommand)]
enum OsCmd {
    /// Look for updates on a node. Changes nothing.
    Check {
        node: String,
    },
    List,
    Show {
        run: String,
    },
    /// Approve exactly these packages. The node drains, then installs only these.
    Approve {
        run: String,
        packages: Vec<String>,
    },
    /// Reboot after an install. Type the node's name to confirm.
    Reboot {
        run: String,
        #[arg(long)]
        confirm: String,
    },
    Cancel {
        run: String,
    },
}

/// Signing happens offline, on your own machine. The private key never goes to the server.
#[derive(Subcommand)]
enum ReleaseCmd {
    /// Make a signing key. Writes the private key (mode 0600) and prints the public key.
    Keygen {
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// Sign a binary. Prints the signature to pass to `release upload`.
    Sign {
        #[arg(long)]
        key: std::path::PathBuf,
        #[arg(long)]
        binary: std::path::PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        os: String,
        #[arg(long)]
        arch: String,
    },
    /// Sign "trust this new key from now on" with the OLD key. Prints JSON for `release rotation`.
    Rotate {
        #[arg(long)]
        old_key: std::path::PathBuf,
        /// Key file made by `release keygen`.
        #[arg(long)]
        new_key: std::path::PathBuf,
    },
    /// Remove a release, e.g. a bad upload that blocks the real one.
    Delete {
        #[arg(long)]
        version: String,
        #[arg(long)]
        os: String,
        #[arg(long)]
        arch: String,
    },
    /// Publish a rotation made by `release rotate`. Agents check it against the key built into them.
    Rotation {
        #[arg(long)]
        new_key: String,
        #[arg(long)]
        signature: String,
    },
    Upload {
        #[arg(long)]
        binary: std::path::PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        os: String,
        #[arg(long)]
        arch: String,
        #[arg(long)]
        signature: String,
    },
    List,
}

#[derive(Subcommand)]
enum ModelCmd {
    List,
    /// Add a model to the catalog. The sha256 and size must match the file.
    Add {
        name: String,
        #[arg(long, value_parser = ["chat", "embed"])]
        kind: String,
        #[arg(long)]
        url: String,
        #[arg(long)]
        sha256: String,
        #[arg(long)]
        size_bytes: i64,
        #[arg(long)]
        layers: i32,
        #[arg(long)]
        kv_bytes_per_token: i64,
        #[arg(long)]
        license: String,
        #[arg(long)]
        ctx: Option<i32>,
        /// Memory llama-server needs besides the weights. Default 512.
        #[arg(long)]
        compute_buffer_mb: Option<i32>,
    },
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
    /// Estimate whether the model fits on a node.
    Fit {
        id: String,
        #[arg(long)]
        node: String,
        #[arg(long)]
        ctx: Option<i32>,
    },
}

#[derive(Subcommand)]
enum PlacementCmd {
    List,
    /// Put a model on a node. Refused if the estimate says it does not fit.
    Add {
        #[arg(long)]
        model: String,
        #[arg(long)]
        node: String,
        #[arg(long)]
        ctx: Option<i32>,
    },
    /// Remove it; the agent unloads the model at its next heartbeat.
    Rm {
        id: String,
    },
}

#[derive(Subcommand)]
enum DlqCmd {
    List,
    Replay { id: String },
    Discard { id: String },
}

/// `mon,22:00-24:00` -> {weekday, start_min, end_min}.
fn parse_window(s: &str) -> Result<Value, String> {
    let bad = || format!("bad window {s:?}: use mon,22:00-24:00");
    let (day, span) = s.split_once(',').ok_or_else(bad)?;
    let weekday = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
        .iter()
        .position(|d| d.eq_ignore_ascii_case(day))
        .ok_or_else(bad)?;
    let (a, b) = span.split_once('-').ok_or_else(bad)?;
    let min = |t: &str| -> Option<u32> {
        let (h, m) = t.split_once(':')?;
        Some(h.parse::<u32>().ok()? * 60 + m.parse::<u32>().ok()?)
    };
    Ok(
        json!({ "weekday": weekday, "start_min": min(a).ok_or_else(bad)?, "end_min": min(b).ok_or_else(bad)? }),
    )
}

fn base(cli: &Cli) -> Result<&str, String> {
    cli.url
        .as_deref()
        .map(|u| u.trim_end_matches('/'))
        .ok_or_else(|| "set --url or HIVER_URL".to_string())
}

/// Offline release tools. Return true if the command was one of them.
fn offline(cmd: &Cmd) -> Option<Result<(), String>> {
    use ed25519_dalek::SigningKey;
    let Cmd::Release(r) = cmd else { return None };
    match r {
        ReleaseCmd::Keygen { out } => Some((|| {
            use std::io::Write;
            let seed: [u8; 32] = rand::random();
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut f = opts
                .open(out)
                .map_err(|e| format!("cannot create {}: {e}", out.display()))?;
            writeln!(f, "{}", hex::encode(seed)).map_err(|e| e.to_string())?;
            println!(
                "private key written to {} (keep it offline, back it up)",
                out.display()
            );
            println!(
                "public key (build the agent with HIVER_RELEASE_PUBKEY=this): {}",
                hex::encode(SigningKey::from_bytes(&seed).verifying_key().to_bytes())
            );
            Ok(())
        })()),
        ReleaseCmd::Sign {
            key,
            binary,
            version,
            os,
            arch,
        } => Some((|| {
            let seed: [u8; 32] = hex::decode(
                std::fs::read_to_string(key)
                    .map_err(|e| e.to_string())?
                    .trim(),
            )
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or("key file is not 64 hex characters")?;
            let bytes = std::fs::read(binary)
                .map_err(|e| format!("cannot read {}: {e}", binary.display()))?;
            let m = hiver_core::release::sign(
                &SigningKey::from_bytes(&seed),
                &bytes,
                version,
                os,
                arch,
            )
            .map_err(|e| e.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&m).map_err(|e| e.to_string())?
            );
            Ok(())
        })()),
        ReleaseCmd::Rotate { old_key, new_key } => Some((|| {
            let read = |p: &std::path::Path| -> Result<SigningKey, String> {
                let seed: [u8; 32] = hex::decode(
                    std::fs::read_to_string(p)
                        .map_err(|e| format!("{}: {e}", p.display()))?
                        .trim(),
                )
                .ok()
                .and_then(|b| b.try_into().ok())
                .ok_or_else(|| format!("{}: not 64 hex characters", p.display()))?;
                Ok(SigningKey::from_bytes(&seed))
            };
            let r = hiver_core::release::sign_rotation(
                &read(old_key)?,
                &read(new_key)?.verifying_key().to_bytes(),
            );
            println!(
                "{}",
                serde_json::to_string_pretty(&r).map_err(|e| e.to_string())?
            );
            Ok(())
        })()),
        _ => None,
    }
}

async fn upload(
    cli: &Cli,
    token: &str,
    binary: &std::path::Path,
    q: [(&str, &str); 4],
) -> Result<(), String> {
    let bytes =
        std::fs::read(binary).map_err(|e| format!("cannot read {}: {e}", binary.display()))?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = http
        .post(
            reqwest::Url::parse_with_params(&format!("{}/v1/admin/releases", base(cli)?), q)
                .map_err(|e| e.to_string())?,
        )
        .bearer_auth(token)
        .body(bytes)
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    let status = resp.status();
    println!("{}", resp.text().await.unwrap_or_default());
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("server answered {status}"))
    }
}

async fn token() -> Result<String, String> {
    if let Ok(t) = std::env::var("HIVERCTL_TOKEN") {
        return Ok(t);
    }
    let (Ok(id), Ok(secret)) = (
        std::env::var("HIVERCTL_CLIENT_ID"),
        std::env::var("HIVERCTL_CLIENT_SECRET"),
    ) else {
        return Err(
            "set HIVERCTL_CLIENT_ID and HIVERCTL_CLIENT_SECRET (SSO service client)".into(),
        );
    };
    let issuer = std::env::var("HIVER_SSO_ISSUER")
        .unwrap_or_else(|_| "https://auth.michael-spisak.com".into());
    if !issuer.starts_with("https://") {
        return Err("HIVER_SSO_ISSUER must be https".into());
    }
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let resp = http
        .post(format!("{}/oidc/token", issuer.trim_end_matches('/')))
        .basic_auth(id, Some(secret))
        .form(&[
            ("grant_type", "client_credentials"),
            ("audience", "hiver"),
            ("scope", "hiver:admin"),
        ])
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    let status = resp.status();
    let body: Value = resp.json().await.map_err(|e| e.without_url().to_string())?;
    body["access_token"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| {
            let why = body["error"].as_str().unwrap_or("no token");
            format!("SSO answered {status}: {why}")
        })
}

async fn call(
    cli: &Cli,
    token: &str,
    m: Method,
    path: &str,
    body: Option<Value>,
) -> Result<(), String> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = http
        .request(m, format!("{}/v1/admin{path}", base(cli)?))
        .bearer_auth(token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.map_err(|e| e.without_url().to_string())?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or(text));
    } else if !text.is_empty() {
        println!("{text}");
    }
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("server answered {status}"))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();
    if let Some(r) = offline(&cli.cmd) {
        if let Err(e) = r {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }
    let result = async {
        let t = token().await?;
        if let Cmd::Release(ReleaseCmd::Upload { binary, version, os, arch, signature }) = &cli.cmd {
            return upload(&cli, &t, binary, [("version", version), ("os", os), ("arch", arch), ("signature", signature)]).await;
        }
        let (m, path, body): (Method, String, Option<Value>) = match &cli.cmd {
            Cmd::App(AppCmd::List) => (Method::GET, "/apps".into(), None),
            Cmd::App(AppCmd::Create {
                name,
                sso_client_id,
                job_types,
            }) => (
                Method::POST,
                "/apps".into(),
                Some(json!(CreateApp {
                    name: name.clone(),
                    sso_client_id: sso_client_id.clone(),
                    allowed_job_types: job_types.clone()
                })),
            ),
            Cmd::App(AppCmd::Webhook { id, url }) => (
                Method::PATCH,
                format!("/apps/{id}"),
                Some(json!(PatchApp {
                    webhook_url: Some(url.clone()),
                    ..PatchApp::default()
                })),
            ),
            Cmd::App(AppCmd::Allow { id, job_types }) => (
                Method::PATCH,
                format!("/apps/{id}"),
                Some(json!(PatchApp {
                    allowed_job_types: Some(job_types.clone()),
                    ..PatchApp::default()
                })),
            ),
            Cmd::App(AppCmd::Ai { id, state }) => (
                Method::PATCH,
                format!("/apps/{id}"),
                Some(json!(PatchApp { ai_enabled: Some(state == "on"), ..PatchApp::default() })),
            ),
            Cmd::App(AppCmd::NewWebhookSecret { id }) => {
                (Method::POST, format!("/apps/{id}/webhook-secret"), None)
            }
            Cmd::Node(NodeCmd::List) => (Method::GET, "/nodes".into(), None),
            Cmd::Node(NodeCmd::Create { name }) => (
                Method::POST,
                "/nodes".into(),
                Some(json!(CreateNode { name: name.clone() })),
            ),
            Cmd::Node(NodeCmd::RotateToken { id }) => {
                (Method::POST, format!("/nodes/{id}/token"), None)
            }
            Cmd::Node(NodeCmd::Revoke { id }) => (Method::DELETE, format!("/nodes/{id}"), None),
            Cmd::Node(NodeCmd::Schedule { id }) => (Method::GET, format!("/nodes/{id}/schedule"), None),
            Cmd::Node(NodeCmd::SetSchedule { id, tz, windows }) => {
                let w: Result<Vec<Value>, String> = windows.iter().map(|w| parse_window(w)).collect();
                (Method::PUT, format!("/nodes/{id}/schedule"), Some(json!({ "tz": tz, "windows": w? })))
            }
            Cmd::Node(NodeCmd::Mode { id, mode, until }) => (Method::POST, format!("/nodes/{id}/mode"), Some(json!({ "mode": mode, "until": until }))),
            Cmd::Node(NodeCmd::Drain { id, state }) => (Method::POST, format!("/nodes/{id}/drain"), Some(json!({ "draining": state == "on" }))),
            Cmd::Node(NodeCmd::Vram { id, mb }) => (Method::PATCH, format!("/nodes/{id}"), Some(json!({ "vram_mb": mb }))),
            Cmd::Model(ModelCmd::List) => (Method::GET, "/models".into(), None),
            Cmd::Model(ModelCmd::Add { name, kind, url, sha256, size_bytes, layers, kv_bytes_per_token, license, ctx, compute_buffer_mb }) => (
                Method::POST,
                "/models".into(),
                Some(json!({ "name": name, "kind": kind, "file_url": url, "sha256": sha256, "size_bytes": size_bytes,
                             "n_layers": layers, "kv_bytes_per_token": kv_bytes_per_token, "license": license, "default_ctx": ctx, "compute_buffer_mb": compute_buffer_mb })),
            ),
            Cmd::Model(ModelCmd::Enable { id }) => (Method::PATCH, format!("/models/{id}"), Some(json!({ "enabled": true }))),
            Cmd::Model(ModelCmd::Disable { id }) => (Method::PATCH, format!("/models/{id}"), Some(json!({ "enabled": false }))),
            Cmd::Model(ModelCmd::Fit { id, node, ctx }) => {
                let c = ctx.map(|c| format!("&ctx={c}")).unwrap_or_default();
                (Method::GET, format!("/models/{id}/fit?node_id={node}{c}"), None)
            }
            Cmd::Placement(PlacementCmd::List) => (Method::GET, "/placements".into(), None),
            Cmd::Placement(PlacementCmd::Add { model, node, ctx }) => (
                Method::POST,
                "/placements".into(),
                Some(json!({ "model_id": model, "node_id": node, "ctx_size": ctx })),
            ),
            Cmd::Placement(PlacementCmd::Rm { id }) => (Method::DELETE, format!("/placements/{id}"), None),
            Cmd::Node(NodeCmd::Update { id }) => (Method::POST, format!("/nodes/{id}/update"), Some(json!({}))),
            Cmd::Os(OsCmd::Check { node }) => (Method::POST, format!("/nodes/{node}/os/check"), Some(json!({}))),
            Cmd::Os(OsCmd::List) => (Method::GET, "/os-runs".into(), None),
            Cmd::Os(OsCmd::Show { run }) => (Method::GET, format!("/os-runs/{run}"), None),
            Cmd::Os(OsCmd::Approve { run, packages }) => (Method::POST, format!("/os-runs/{run}/approve"), Some(json!({ "packages": packages }))),
            Cmd::Os(OsCmd::Reboot { run, confirm }) => (Method::POST, format!("/os-runs/{run}/reboot"), Some(json!({ "confirm": confirm }))),
            Cmd::Os(OsCmd::Cancel { run }) => (Method::POST, format!("/os-runs/{run}/cancel"), Some(json!({}))),
            Cmd::Release(ReleaseCmd::Rotation { new_key, signature }) => (Method::POST, "/releases/rotation".into(), Some(json!({ "new_key": new_key, "signature": signature }))),
            Cmd::Release(ReleaseCmd::Delete { version, os, arch }) => {
                (Method::DELETE, format!("/releases/{version}?os={os}&arch={arch}"), None)
            }
            Cmd::Release(ReleaseCmd::List) => (Method::GET, "/releases".into(), None),
            Cmd::Release(_) => return Err("unreachable".into()),
            Cmd::Dlq(DlqCmd::List) => (Method::GET, "/dlq".into(), None),
            Cmd::Dlq(DlqCmd::Replay { id }) => (Method::POST, format!("/dlq/{id}/replay"), None),
            Cmd::Dlq(DlqCmd::Discard { id }) => (Method::DELETE, format!("/dlq/{id}"), None),
            Cmd::Audit { limit } => (Method::GET, format!("/audit?limit={limit}"), None),
        };
        call(&cli, &t, m, &path, body).await
    }
    .await;
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::parse_window;

    #[test]
    fn windows_parse() {
        assert_eq!(
            parse_window("mon,22:00-24:00").unwrap(),
            serde_json::json!({"weekday":0,"start_min":1320,"end_min":1440})
        );
        assert_eq!(parse_window("SUN,00:30-02:00").unwrap()["weekday"], 6);
        for bad in ["", "mon", "xyz,1:00-2:00", "mon,1-2", "mon,aa:bb-cc:dd"] {
            assert!(parse_window(bad).is_err(), "{bad}");
        }
    }
}
