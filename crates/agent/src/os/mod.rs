//! OS updates behind one trait. Linux is implemented; other systems say so instead of guessing.

pub mod linux;
pub mod windows;

use hiver_core::api::cmd::{CheckResult, InstallResult};

#[async_trait::async_trait]
pub trait OsOps: Send + Sync {
    /// Refresh package lists and report what could be upgraded.
    async fn list_updates(&self) -> Result<CheckResult, String>;
    /// Install exactly these packages. Nothing else.
    async fn install(&self, packages: &[String]) -> Result<InstallResult, String>;
    async fn reboot(&self) -> Result<(), String>;
}

/// macOS: not built.
pub struct Unsupported;

#[async_trait::async_trait]
impl OsOps for Unsupported {
    async fn list_updates(&self) -> Result<CheckResult, String> {
        Err(format!(
            "OS updates are not implemented for {}",
            std::env::consts::OS
        ))
    }
    async fn install(&self, _: &[String]) -> Result<InstallResult, String> {
        Err(format!(
            "OS updates are not implemented for {}",
            std::env::consts::OS
        ))
    }
    async fn reboot(&self) -> Result<(), String> {
        Err(format!(
            "reboot is not implemented for {}",
            std::env::consts::OS
        ))
    }
}

pub fn for_this_machine() -> Box<dyn OsOps> {
    if cfg!(target_os = "linux") {
        Box::new(linux::Linux)
    } else if cfg!(windows) {
        Box::new(windows::Windows)
    } else {
        Box::new(Unsupported)
    }
}
