//! hiverctl commands that need no server: key generation, signing, rotation.

use std::{path::PathBuf, process::Command};

use ed25519_dalek::SigningKey;
use hiver_core::release::{self, Manifest, Rotation};

fn dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("hiverctl-test-{}", uuid_like()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn uuid_like() -> String {
    format!(
        "{:x}{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn ctl(args: &[&str]) -> (bool, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_hiverctl"))
        .args(args)
        .env_remove("HIVER_URL")
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into(),
        String::from_utf8_lossy(&o.stderr).into(),
    )
}

fn keygen(path: &std::path::Path) -> [u8; 32] {
    let (ok, out, err) = ctl(&["release", "keygen", "--out", path.to_str().unwrap()]);
    assert!(ok, "{err}");
    let pk = out
        .lines()
        .find_map(|l| l.rsplit(": ").next().filter(|h| h.len() == 64))
        .expect("public key line");
    hex::decode(pk).unwrap().try_into().unwrap()
}

#[test]
fn keygen_writes_a_private_file_and_never_overwrites() {
    let d = dir();
    let k = d.join("key");
    let public = keygen(&k);
    let seed: [u8; 32] = hex::decode(std::fs::read_to_string(&k).unwrap().trim())
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(
        SigningKey::from_bytes(&seed).verifying_key().to_bytes(),
        public
    );
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&k).unwrap().permissions())
            & 0o777,
        0o600
    );
    let (ok, _, err) = ctl(&["release", "keygen", "--out", k.to_str().unwrap()]);
    assert!(!ok && err.contains("cannot create"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&k).unwrap().trim().len(),
        64,
        "old key intact"
    );
}

#[test]
fn sign_output_verifies_with_the_public_key() {
    let d = dir();
    let (k, bin) = (d.join("key"), d.join("agent"));
    let public = keygen(&k);
    std::fs::write(&bin, vec![3u8; 2048]).unwrap();
    let (ok, out, err) = ctl(&[
        "release",
        "sign",
        "--key",
        k.to_str().unwrap(),
        "--binary",
        bin.to_str().unwrap(),
        "--version",
        "1.2.3",
        "--os",
        "linux",
        "--arch",
        "x86_64",
    ]);
    assert!(ok, "{err}");
    let m: Manifest = serde_json::from_str(&out).unwrap();
    assert!(release::verify(&public, &m, &[3u8; 2048], "linux", "x86_64", "1.2.2").is_ok());
    assert!(release::verify(&public, &m, &[4u8; 2048], "linux", "x86_64", "1.2.2").is_err());
    // Bad input is refused, nothing printed.
    let (ok, out, _) = ctl(&[
        "release",
        "sign",
        "--key",
        k.to_str().unwrap(),
        "--binary",
        bin.to_str().unwrap(),
        "--version",
        "v1",
        "--os",
        "linux",
        "--arch",
        "x86_64",
    ]);
    assert!(!ok && out.is_empty());
    let (ok, _, err) = ctl(&[
        "release",
        "sign",
        "--key",
        d.join("missing").to_str().unwrap(),
        "--binary",
        bin.to_str().unwrap(),
        "--version",
        "1.0.0",
        "--os",
        "linux",
        "--arch",
        "x86_64",
    ]);
    assert!(!ok && !err.is_empty());
}

#[test]
fn rotate_is_signed_by_the_old_key() {
    let d = dir();
    let (old, new) = (d.join("old"), d.join("new"));
    let (old_pub, new_pub) = (keygen(&old), keygen(&new));
    let (ok, out, err) = ctl(&[
        "release",
        "rotate",
        "--old-key",
        old.to_str().unwrap(),
        "--new-key",
        new.to_str().unwrap(),
    ]);
    assert!(ok, "{err}");
    let r: Rotation = serde_json::from_str(&out).unwrap();
    assert_eq!(
        release::resolve_key(&old_pub, std::slice::from_ref(&r)),
        new_pub
    );
    assert_eq!(
        release::resolve_key(&[7; 32], &[r]),
        [7; 32],
        "useless to anyone else"
    );
}

#[test]
fn online_commands_need_a_url_and_args_are_checked() {
    let (ok, _, err) = ctl(&["os", "list"]);
    assert!(!ok);
    assert!(
        err.contains("HIVER_URL") || err.contains("--url") || err.contains("HIVERCTL_CLIENT_ID"),
        "{err}"
    );
    let (ok, _, err) = ctl(&["os", "reboot", "some-run"]);
    assert!(
        !ok && err.contains("--confirm"),
        "reboot cannot skip the typed name: {err}"
    );
    assert!(!ctl(&["release", "upload", "--binary", "x"]).0);
}
