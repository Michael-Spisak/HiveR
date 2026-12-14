//! Self-update. Download, check the hash, check the signature, refuse a downgrade, then swap the file.
//! Nothing is installed before every check passes. The caller restarts the process.

use std::path::Path;

use hiver_core::release::{self, Manifest, ReleaseError};

use crate::client::{Client, ClientError};

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("no release published for this machine")]
    NoRelease,
    #[error("release rejected: {0}")]
    Rejected(#[from] ReleaseError),
    #[error("server: {0}")]
    Client(#[from] ClientError),
    #[error("cannot write the new binary: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Already on the newest release (or nothing newer is published).
    Current,
    /// The file at `exe` is replaced. Restart to run it.
    Replaced { version: String },
}

/// `exe` is the running binary. The old one stays beside it as `<name>.prev` for a manual rollback.
pub async fn update(
    client: &Client,
    pubkey: &[u8; 32],
    current: &str,
    exe: &Path,
) -> Result<Outcome, UpdateError> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let Some(f) = client.fetch_release(os, arch).await? else {
        return Err(UpdateError::NoRelease);
    };
    let (manifest, bytes) = (f.manifest, f.bytes);
    // The key built into this binary is the root. Rotations count only if the chain from it is valid.
    let key = release::resolve_key(pubkey, &f.rotations);
    match release::verify(&key, &manifest, &bytes, os, arch, current) {
        Ok(()) => {}
        Err(ReleaseError::NotNewer { .. }) if manifest.version == current => {
            return Ok(Outcome::Current);
        }
        Err(e) => return Err(e.into()),
    }
    install(exe, &bytes, &manifest).await?;
    Ok(Outcome::Replaced {
        version: manifest.version,
    })
}

/// Write beside the target, keep the old file, then rename over it (atomic on one filesystem).
async fn install(exe: &Path, bytes: &[u8], m: &Manifest) -> std::io::Result<()> {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let new = exe.with_file_name(format!("{name}.new"));
    let prev = exe.with_file_name(format!("{name}.prev"));
    tokio::fs::write(&new, bytes).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).await?;
    }
    if tokio::fs::metadata(exe).await.is_ok() {
        tokio::fs::copy(exe, &prev).await?;
    }
    tracing::info!(version = %m.version, "installing signed release");
    if let Err(e) = tokio::fs::rename(&new, exe).await {
        let _ = tokio::fs::remove_file(&new).await;
        return Err(e);
    }
    Ok(())
}
