use std::{path::PathBuf, time::Duration};

#[derive(Debug, Clone)]
pub struct Config {
    pub server_url: String,
    /// Cloudflare Access service token for this node.
    pub access_client_id: String,
    pub access_client_secret: String,
    /// `hvr_node_...`. Revocable on the server.
    pub node_token: String,
    pub work_dir: PathBuf,
    pub job_types: Vec<String>,
    pub max_slots: i32,
    pub heartbeat: Duration,
    /// Must equal the server's lease. Used to fence jobs when the server is unreachable.
    pub lease: Duration,
    pub claim_wait_secs: u32,
    /// Hosts models may be downloaded from (redirects too). Empty = AI is off on this node.
    pub model_hosts: Vec<String>,
    pub llama_bin: String,
    pub models_dir: PathBuf,
    /// After a window ends (or a drain starts) running jobs get this long to finish.
    pub drain_grace: Duration,
    /// Release public key, fixed when the binary is built (`HIVER_RELEASE_PUBKEY=<64 hex> cargo build`).
    /// There is no runtime setting: whoever can change the environment must not be able to swap the key.
    pub release_pubkey: Option<[u8; 32]>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let get = |k: &str| std::env::var(k).map_err(|_| format!("{k} is required"));
        let num = |k: &str, d: u64| -> Result<u64, String> {
            match std::env::var(k) {
                Ok(v) => v.parse().map_err(|_| format!("{k} must be a number")),
                Err(_) => Ok(d),
            }
        };
        let server_url = get("HIVER_SERVER_URL")?.trim_end_matches('/').to_owned();
        if !(server_url.starts_with("https://")
            || server_url.starts_with("http://127.0.0.1")
            || server_url.starts_with("http://localhost"))
        {
            return Err("HIVER_SERVER_URL must be https (plain http only for loopback)".into());
        }
        let access_client_id = get("HIVER_ACCESS_CLIENT_ID")?;
        let access_client_secret = secret("HIVER_ACCESS_CLIENT_SECRET")?;
        let node_token = secret("HIVER_NODE_TOKEN")?;
        let job_types: Vec<String> = get("HIVER_JOB_TYPES")?
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let work_dir = PathBuf::from(get("HIVER_WORK_DIR")?);
        let models_dir = std::env::var("HIVER_MODELS_DIR")
            .map_or_else(|_| work_dir.join("models"), PathBuf::from);
        let model_hosts = std::env::var("HIVER_MODEL_HOSTS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        Ok(Self {
            server_url,
            access_client_id,
            access_client_secret,
            node_token,
            work_dir,
            job_types,
            max_slots: i32::try_from(num("HIVER_MAX_SLOTS", 2)?)
                .map_err(|_| "HIVER_MAX_SLOTS too large")?,
            // Replaced by the server's values at registration.
            heartbeat: Duration::from_secs(15),
            lease: Duration::from_secs(60),
            claim_wait_secs: u32::try_from(num("HIVER_CLAIM_WAIT_SECS", 20)?)
                .map_err(|_| "HIVER_CLAIM_WAIT_SECS too large")?,
            model_hosts,
            llama_bin: std::env::var("HIVER_LLAMA_BIN").unwrap_or_else(|_| "llama-server".into()),
            models_dir,
            drain_grace: Duration::from_secs(num("HIVER_DRAIN_GRACE_SECS", 600)?),
            release_pubkey: option_env!("HIVER_RELEASE_PUBKEY")
                .and_then(|h| hex::decode(h).ok())
                .and_then(|b| b.try_into().ok()),
        })
    }
}

/// `NAME`, or the file named by `NAME_FILE`. Files must not be readable by group or others.
fn secret(name: &str) -> Result<String, String> {
    let Ok(path) = std::env::var(format!("{name}_FILE")) else {
        return std::env::var(name).map_err(|_| format!("{name} or {name}_FILE is required"));
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .map_err(|e| format!("cannot stat {path}: {e}"))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!("{path} must not be readable by group or others"));
        }
    }
    std::fs::read_to_string(&path)
        .map(|s| s.trim().to_owned())
        .map_err(|e| format!("cannot read {path}: {e}"))
}
