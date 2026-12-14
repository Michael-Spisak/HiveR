//! Server configuration from the environment. Secrets may come from files (`NAME_FILE`),
//! which must not be readable by group or others.

use std::{net::SocketAddr, path::PathBuf};

#[derive(Clone)]
pub struct Config {
    pub database_url: String,
    pub bind: SocketAddr,
    pub lease_secs: i32,
    /// `<team>.cloudflareaccess.com`
    pub access_team_domain: String,
    pub aud_api: String,
    pub aud_agent: String,
    pub aud_admin: String,
    pub master_key: [u8; 32],
    pub blob_dir: PathBuf,
    pub blob_max_bytes: u64,
    /// `HIVER_UI_AUTH=access` turns the Cloudflare Access login on for the dashboard. Default: off.
    pub ui_login: bool,
}

/// Read `NAME`, or the file named by `NAME_FILE`. Refuses group/other-readable secret files.
fn secret(name: &str) -> Result<String, String> {
    if let Ok(path) = std::env::var(format!("{name}_FILE")) {
        check_file_mode(&path)?;
        return std::fs::read_to_string(&path)
            .map(|s| s.trim().to_owned())
            .map_err(|e| format!("cannot read {path}: {e}"));
    }
    std::env::var(name).map_err(|_| format!("{name} (or {name}_FILE) is required"))
}

#[cfg(unix)]
pub fn check_file_mode(path: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("cannot stat {path}: {e}"))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "{path} must not be readable by group or others (mode {:o})",
            mode & 0o777
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn check_file_mode(_: &str) -> Result<(), String> {
    Ok(())
}

pub fn parse_master_key(hex_key: &str) -> Result<[u8; 32], String> {
    let bytes = hex::decode(hex_key.trim()).map_err(|_| "master key must be hex".to_string())?;
    bytes
        .try_into()
        .map_err(|_| "master key must be 32 bytes (64 hex characters)".to_string())
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let get = |k: &str| std::env::var(k).map_err(|_| format!("{k} is required"));
        let bind: SocketAddr = std::env::var("HIVER_BIND")
            .unwrap_or_else(|_| "127.0.0.1:8080".into())
            .parse()
            .map_err(|_| "HIVER_BIND is not an address".to_string())?;
        if !bind.ip().is_loopback() {
            return Err(
                "HIVER_BIND must be a loopback address (cloudflared connects locally)".into(),
            );
        }
        let team = get("HIVER_ACCESS_TEAM_DOMAIN")?;
        if !team.ends_with(".cloudflareaccess.com") || team.contains('/') {
            return Err(
                "HIVER_ACCESS_TEAM_DOMAIN must look like <team>.cloudflareaccess.com".into(),
            );
        }
        Ok(Self {
            database_url: secret("DATABASE_URL")?,
            bind,
            lease_secs: std::env::var("HIVER_LEASE_SECS")
                .ok()
                .map(|v| v.parse())
                .transpose()
                .map_err(|_| "HIVER_LEASE_SECS")?
                .unwrap_or(60),
            access_team_domain: team,
            aud_api: get("HIVER_AUD_API")?,
            aud_agent: get("HIVER_AUD_AGENT")?,
            aud_admin: get("HIVER_AUD_ADMIN")?,
            master_key: parse_master_key(&secret("HIVER_MASTER_KEY")?)?,
            blob_dir: PathBuf::from(get("HIVER_BLOB_DIR")?),
            blob_max_bytes: std::env::var("HIVER_BLOB_MAX_BYTES")
                .ok()
                .map(|v| v.parse())
                .transpose()
                .map_err(|_| "HIVER_BLOB_MAX_BYTES")?
                .unwrap_or(256 * 1024 * 1024),
            ui_login: match std::env::var("HIVER_UI_AUTH").as_deref() {
                Ok("access") => true,
                Ok("none") | Err(_) => false,
                Ok(_) => return Err("HIVER_UI_AUTH must be `access` or `none`".into()),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_key_parsing() {
        assert!(parse_master_key(&"ab".repeat(32)).is_ok());
        assert!(parse_master_key(&"ab".repeat(31)).is_err());
        assert!(parse_master_key("zz").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn secret_file_modes() {
        use std::os::unix::fs::PermissionsExt;
        let p = std::env::temp_dir().join(format!("hiver-mode-{}", std::process::id()));
        std::fs::write(&p, "x").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_file_mode(p.to_str().unwrap()).is_ok());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(check_file_mode(p.to_str().unwrap()).is_err());
        std::fs::remove_file(&p).unwrap();
    }
}
