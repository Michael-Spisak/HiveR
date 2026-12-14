//! Debian/Ubuntu. Fixed argument lists, no shell. Root work goes through two helper scripts and
//! `systemctl reboot`, and the sudoers file names exactly those (see deploy/linux/).

use std::{process::Stdio, time::Duration};

use hiver_core::api::cmd::{CheckResult, InstallResult, Package, valid_package_name};
use tokio::{io::AsyncReadExt, process::Command};

use super::OsOps;

const HELPER_UPDATE: &str = "/usr/local/lib/hiver/os-update";
const HELPER_INSTALL: &str = "/usr/local/lib/hiver/os-install";
const REBOOT_FLAG: &str = "/var/run/reboot-required";
const TAIL: usize = 8 * 1024;
const LIMIT: Duration = Duration::from_secs(45 * 60);

#[derive(Default)]
pub struct Linux;

/// Run a fixed command, return (success, last 8 KiB of stdout+stderr).
async fn run(prog: &str, args: &[&str]) -> Result<(bool, String), String> {
    let mut child = Command::new(prog)
        .args(args)
        .env_clear()
        .env("LANG", "C")
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start {prog}: {e}"))?;
    let (mut out, mut err) = (child.stdout.take(), child.stderr.take());
    let read = async {
        let (mut a, mut b) = (String::new(), String::new());
        if let Some(o) = out.as_mut() {
            let _ = o.read_to_string(&mut a).await;
        }
        if let Some(e) = err.as_mut() {
            let _ = e.read_to_string(&mut b).await;
        }
        a.push_str(&b);
        a
    };
    let text = tokio::time::timeout(LIMIT, async {
        let t = read.await;
        (child.wait().await, t)
    })
    .await
    .map_err(|_| format!("{prog} took longer than {LIMIT:?}"))?;
    let ok = text.0.is_ok_and(|s| s.success());
    Ok((ok, tail(&text.1)))
}

fn tail(s: &str) -> String {
    let start = s.len().saturating_sub(TAIL);
    let mut i = start;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    s[i..].to_owned()
}

/// Parse `apt-get -s upgrade`. Lines look like
/// `Inst libssl3 [3.0.2-1] (3.0.2-2 Ubuntu:22.04/jammy-updates [amd64])`; a new dependency has no `[old]`.
pub fn parse_simulation(out: &str) -> Vec<Package> {
    let mut v: Vec<Package> = out
        .lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("Inst ")?;
            let (name, rest) = rest.split_once(' ')?;
            if !valid_package_name(name) {
                return None;
            }
            let from = rest
                .strip_prefix('[')
                .and_then(|r| r.split_once(']'))
                .map(|(f, _)| f.to_owned())
                .unwrap_or_default();
            let to = rest
                .split_once('(')
                .map(|(_, r)| r.split_whitespace().next().unwrap_or("").to_owned())
                .unwrap_or_default();
            Some(Package {
                name: name.to_owned(),
                from,
                to,
            })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v.dedup_by(|a, b| a.name == b.name);
    v
}

fn reboot_required() -> bool {
    std::path::Path::new(REBOOT_FLAG).exists()
}

#[async_trait::async_trait]
impl OsOps for Linux {
    async fn list_updates(&self) -> Result<CheckResult, String> {
        let (ok, log) = run("/usr/bin/sudo", &["-n", HELPER_UPDATE]).await?;
        if !ok {
            return Err(format!("apt-get update failed: {log}"));
        }
        let (ok, out) = run("/usr/bin/apt-get", &["-s", "upgrade"]).await?;
        if !ok {
            return Err(format!("apt-get -s upgrade failed: {out}"));
        }
        Ok(CheckResult {
            packages: parse_simulation(&out),
            reboot_required: reboot_required(),
        })
    }

    async fn install(&self, packages: &[String]) -> Result<InstallResult, String> {
        if packages.is_empty() || packages.iter().any(|p| !valid_package_name(p)) {
            return Err("refusing: empty or invalid package list".into());
        }
        let mut args = vec!["-n", HELPER_INSTALL];
        args.extend(packages.iter().map(String::as_str));
        let (ok, log) = run("/usr/bin/sudo", &args).await?;
        if !ok {
            return Err(log);
        }
        Ok(InstallResult {
            installed: packages.to_vec(),
            reboot_required: reboot_required(),
            log_tail: log,
        })
    }

    async fn reboot(&self) -> Result<(), String> {
        let (ok, log) = run("/usr/bin/sudo", &["-n", "/usr/bin/systemctl", "reboot"]).await?;
        if ok { Ok(()) } else { Err(log) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_upgrade_simulation() {
        let out = "Reading package lists...\nThe following packages will be upgraded:\n  curl libssl3\n\
Inst libssl3 [3.0.2-0ubuntu1.15] (3.0.2-0ubuntu1.16 Ubuntu:22.04/jammy-updates, Ubuntu:22.04/jammy-security [amd64])\n\
Inst curl [7.81.0-1ubuntu1.18] (7.81.0-1ubuntu1.20 Ubuntu:22.04/jammy-updates [amd64])\n\
Inst libnew1 (1.2-3 Ubuntu:22.04/jammy [amd64])\n\
Conf libssl3 (3.0.2-0ubuntu1.16 Ubuntu:22.04/jammy-updates [amd64])\n";
        let p = parse_simulation(out);
        assert_eq!(
            p.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(),
            ["curl", "libnew1", "libssl3"]
        );
        assert_eq!(
            (p[0].from.as_str(), p[0].to.as_str()),
            ("7.81.0-1ubuntu1.18", "7.81.0-1ubuntu1.20")
        );
        assert_eq!((p[1].from.as_str(), p[1].to.as_str()), ("", "1.2-3"));
    }

    #[test]
    fn hostile_names_in_output_are_dropped() {
        assert!(
            parse_simulation("Inst a;rm [1] (2 x)\nInst -rf [1] (2 x)\nInst Bad [1] (2 x)")
                .is_empty()
        );
    }

    #[test]
    fn tail_keeps_the_end_and_never_splits_a_char() {
        let s = "é".repeat(TAIL);
        let t = tail(&s);
        assert!(t.len() <= TAIL && t.chars().all(|c| c == 'é'));
    }
}
