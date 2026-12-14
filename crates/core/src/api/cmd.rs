//! Commands the server queues for a node. They ride the heartbeat response and are acknowledged by id.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A package the admin may approve. Names are checked again by the root helper on the node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub name: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandKind {
    OsCheck,
    OsInstall { packages: Vec<String> },
    Reboot,
    AgentUpdate,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    pub id: Uuid,
    #[serde(flatten)]
    pub kind: CommandKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AckRequest {
    /// acked | failed
    pub state: String,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
}

/// Result of `os_check`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CheckResult {
    pub packages: Vec<Package>,
    pub reboot_required: bool,
}

/// Result of `os_install`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InstallResult {
    pub installed: Vec<String>,
    pub reboot_required: bool,
    /// Last bytes of the tool output.
    pub log_tail: String,
}

/// A package name apt will accept and our root helper will accept. Same rule in both places.
pub fn valid_package_name(s: &str) -> bool {
    let b = s.as_bytes();
    (2..=100).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'.' | b':')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names() {
        for ok in ["curl", "libssl3", "g++-12", "python3.12", "libc6:amd64"] {
            assert!(valid_package_name(ok), "{ok}");
        }
        for bad in [
            "",
            "a",
            "-rf",
            "Curl",
            "a b",
            "a;b",
            "a$(x)",
            "../x",
            "a\nb",
            "--install-recommends",
            "a*",
        ] {
            assert!(!valid_package_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn command_wire_shape() {
        let c = Command {
            id: Uuid::nil(),
            kind: CommandKind::OsInstall {
                packages: vec!["curl".into()],
            },
        };
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["kind"], "os_install");
        assert_eq!(v["packages"][0], "curl");
        assert!(serde_json::from_str::<Command>(&v.to_string()).is_ok());
    }
}
