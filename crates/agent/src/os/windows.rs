//! Windows Update Agent (WUA) through PowerShell's COM bridge, run from the SYSTEM service.
//!
//! UNVERIFIED on a real Windows machine. The parsing and argument checks below are tested on any OS;
//! the script itself is not. Package names are lowercase KB ids ("kb5034441").
//! The script is a fixed constant. Input goes in through environment variables, never into the script text.

use std::{process::Stdio, time::Duration};

use hiver_core::api::cmd::{CheckResult, InstallResult, Package, valid_package_name};
use serde::Deserialize;
use tokio::{io::AsyncReadExt, process::Command};

use super::OsOps;

const LIMIT: Duration = Duration::from_secs(90 * 60);

const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$session = New-Object -ComObject Microsoft.Update.Session
$found = $session.CreateUpdateSearcher().Search("IsInstalled=0 and IsHidden=0 and Type='Software'").Updates
$rebootKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired'
function Kbs($u) { foreach ($k in $u.KBArticleIDs) { 'kb' + $k } }
if ($env:HIVER_WUA_MODE -eq 'check') {
  $list = @()
  foreach ($u in $found) { foreach ($k in (Kbs $u)) { $list += @{ name = $k; from = ''; to = [string]$u.Title } } }
  @{ packages = $list; reboot_required = (Test-Path $rebootKey) } | ConvertTo-Json -Compress -Depth 4
} elseif ($env:HIVER_WUA_MODE -eq 'install') {
  $want = $env:HIVER_WUA_KBS -split ','
  $coll = New-Object -ComObject Microsoft.Update.UpdateColl
  $names = @()
  foreach ($u in $found) {
    $hit = @(Kbs $u | Where-Object { $want -contains $_ })
    if ($hit.Count -gt 0) {
      if (-not $u.EulaAccepted) { $u.AcceptEula() }
      [void]$coll.Add($u); $names += $hit
    }
  }
  if ($coll.Count -eq 0) { throw 'none of the approved updates is available' }
  $d = $session.CreateUpdateDownloader(); $d.Updates = $coll; [void]$d.Download()
  $i = $session.CreateUpdateInstaller(); $i.Updates = $coll; $r = $i.Install()
  @{ installed = $names; reboot_required = [bool]$r.RebootRequired; result_code = [int]$r.ResultCode } | ConvertTo-Json -Compress -Depth 4
} else { throw 'bad mode' }
"#;

pub struct Windows;

#[derive(Deserialize)]
struct RawPkg {
    name: String,
    #[serde(default)]
    to: String,
}

#[derive(Deserialize)]
struct RawCheck {
    #[serde(default)]
    packages: Vec<RawPkg>,
    #[serde(default)]
    reboot_required: bool,
}

#[derive(Deserialize)]
struct RawInstall {
    #[serde(default)]
    installed: Vec<String>,
    #[serde(default)]
    reboot_required: bool,
    result_code: i32,
}

/// The JSON is the last line that starts with `{`; PowerShell may print warnings before it.
fn json_line(out: &str) -> Option<&str> {
    out.lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with('{'))
}

pub fn parse_check(out: &str) -> Result<CheckResult, String> {
    let raw: RawCheck = serde_json::from_str(json_line(out).ok_or("no result from PowerShell")?)
        .map_err(|e| e.to_string())?;
    let mut packages: Vec<Package> = raw
        .packages
        .into_iter()
        .filter(|p| valid_package_name(&p.name))
        .map(|p| Package {
            name: p.name,
            from: String::new(),
            to: p.to.chars().take(200).collect(),
        })
        .collect();
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    packages.dedup_by(|a, b| a.name == b.name);
    Ok(CheckResult {
        packages,
        reboot_required: raw.reboot_required,
    })
}

/// WUA result codes: 2 = succeeded. 3 (succeeded with errors) is treated as failure on purpose.
pub fn parse_install(out: &str, requested: &[String]) -> Result<InstallResult, String> {
    let raw: RawInstall = serde_json::from_str(json_line(out).ok_or("no result from PowerShell")?)
        .map_err(|e| e.to_string())?;
    if raw.result_code != 2 {
        return Err(format!(
            "Windows Update result code {} (2 = succeeded)",
            raw.result_code
        ));
    }
    // Report only what an admin approved, whatever the script said.
    let installed = raw
        .installed
        .into_iter()
        .filter(|n| requested.contains(n))
        .collect();
    Ok(InstallResult {
        installed,
        reboot_required: raw.reboot_required,
        log_tail: String::new(),
    })
}

async fn powershell(mode: &str, kbs: &str) -> Result<String, String> {
    let mut child = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            SCRIPT,
        ])
        .env("HIVER_WUA_MODE", mode)
        .env("HIVER_WUA_KBS", kbs)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot start powershell: {e}"))?;
    let (mut o, mut e) = (child.stdout.take(), child.stderr.take());
    let run = async {
        let (mut a, mut b) = (String::new(), String::new());
        // Both pipes at once: a full stderr pipe must not stall stdout.
        let ra = async {
            if let Some(o) = o.as_mut() {
                let _ = o.read_to_string(&mut a).await;
            }
        };
        let rb = async {
            if let Some(e) = e.as_mut() {
                let _ = e.read_to_string(&mut b).await;
            }
        };
        tokio::join!(ra, rb);
        (child.wait().await, a, b)
    };
    let (st, out, err) = tokio::time::timeout(LIMIT, run)
        .await
        .map_err(|_| "Windows Update took longer than 90 minutes".to_string())?;
    if st.is_ok_and(|s| s.success()) {
        Ok(out)
    } else {
        Err(err
            .chars()
            .rev()
            .take(4096)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect())
    }
}

#[async_trait::async_trait]
impl OsOps for Windows {
    async fn list_updates(&self) -> Result<CheckResult, String> {
        parse_check(&powershell("check", "").await?)
    }

    async fn install(&self, packages: &[String]) -> Result<InstallResult, String> {
        if packages.is_empty()
            || packages
                .iter()
                .any(|p| !valid_package_name(p) || !p.starts_with("kb"))
        {
            return Err("refusing: empty list or a name that is not a KB id".into());
        }
        parse_install(&powershell("install", &packages.join(",")).await?, packages)
    }

    async fn reboot(&self) -> Result<(), String> {
        let st = Command::new("shutdown.exe")
            .args(["/r", "/t", "5", "/c", "HiveR OS update"])
            .status()
            .await
            .map_err(|e| e.to_string())?;
        if st.success() {
            Ok(())
        } else {
            Err(format!("shutdown.exe exited with {st}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_output_is_parsed_and_cleaned() {
        let out = "WARNING: something\n{\"packages\":[{\"name\":\"kb5034441\",\"from\":\"\",\"to\":\"2024-01 Security Update\"},{\"name\":\"kb1; calc\",\"to\":\"x\"},{\"name\":\"kb5034441\",\"to\":\"dup\"}],\"reboot_required\":true}\n";
        let r = parse_check(out).unwrap();
        assert_eq!(r.packages.len(), 1, "bad name and duplicate dropped");
        assert_eq!(
            (r.packages[0].name.as_str(), r.reboot_required),
            ("kb5034441", true)
        );
        assert!(parse_check("no json here").is_err());
        assert!(parse_check("{\"packages\":5}").is_err());
    }

    #[test]
    fn only_result_code_2_counts_and_only_approved_names_are_reported() {
        let req = vec!["kb1000".to_string()];
        let ok = parse_install(
            "{\"installed\":[\"kb1000\",\"kb2000\"],\"reboot_required\":true,\"result_code\":2}",
            &req,
        )
        .unwrap();
        assert_eq!((ok.installed, ok.reboot_required), (req.clone(), true));
        assert!(
            parse_install(
                "{\"installed\":[\"kb1000\"],\"reboot_required\":false,\"result_code\":3}",
                &req
            )
            .is_err()
        );
        assert!(parse_install("{\"installed\":[],\"result_code\":4}", &req).is_err());
    }

    #[tokio::test]
    async fn install_refuses_bad_names_before_starting_anything() {
        for bad in [
            vec![],
            vec!["curl".to_string()],
            vec!["kb1;calc".to_string()],
        ] {
            assert!(
                Windows
                    .install(&bad)
                    .await
                    .unwrap_err()
                    .starts_with("refusing"),
                "{bad:?}"
            );
        }
    }
}
