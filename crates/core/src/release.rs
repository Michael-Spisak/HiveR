//! Signed agent releases. The private key lives offline; the agent carries the public key.
//!
//! Signed message: a fixed tag, then sha256(binary), version, os and arch, each followed by a zero byte.
//! The tag stops a signature from being reused for anything else. The zero bytes stop two different
//! (version, os, arch) triples from producing the same bytes.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const TAG: &[u8] = b"hiver-release-v1\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

impl Version {
    /// Strict `MAJOR.MINOR.PATCH`. No prefix, no suffix, no leading `+`.
    pub fn parse(s: &str) -> Option<Self> {
        let mut it = s.split('.');
        let mut n = || -> Option<u64> {
            let p = it.next()?;
            (!p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p == "0" || !p.starts_with('0')))
            .then(|| p.parse().ok())?
        };
        let v = Self(n()?, n()?, n()?);
        it.next().is_none().then_some(v)
    }
}

/// What the server hands out and what the agent checks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    pub os: String,
    pub arch: String,
    pub sha256: String,
    pub signature: String,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ReleaseError {
    #[error("bad manifest")]
    BadManifest,
    #[error("file does not match the signed hash")]
    HashMismatch,
    #[error("signature is not valid")]
    BadSignature,
    #[error("version {offered} is not newer than {current}")]
    NotNewer { offered: String, current: String },
    #[error("release is for {0}, not this machine")]
    WrongTarget(String),
}

fn message(sha256: &[u8], version: &str, os: &str, arch: &str) -> Vec<u8> {
    let mut m = TAG.to_vec();
    for part in [sha256, version.as_bytes(), os.as_bytes(), arch.as_bytes()] {
        m.extend_from_slice(part);
        m.push(0);
    }
    m
}

/// Offline signing tool. Returns the manifest to publish.
pub fn sign(
    key: &SigningKey,
    binary: &[u8],
    version: &str,
    os: &str,
    arch: &str,
) -> Result<Manifest, ReleaseError> {
    Version::parse(version).ok_or(ReleaseError::BadManifest)?;
    let sha = Sha256::digest(binary);
    let sig = key.sign(&message(&sha, version, os, arch));
    Ok(Manifest {
        version: version.into(),
        os: os.into(),
        arch: arch.into(),
        sha256: hex::encode(sha),
        signature: hex::encode(sig.to_bytes()),
    })
}

/// Agent side. Checks in this order: target, hash of the bytes, signature, and that the version is newer.
pub fn verify(
    pubkey: &[u8; 32],
    m: &Manifest,
    binary: &[u8],
    my_os: &str,
    my_arch: &str,
    current: &str,
) -> Result<(), ReleaseError> {
    if m.os != my_os || m.arch != my_arch {
        return Err(ReleaseError::WrongTarget(format!("{}/{}", m.os, m.arch)));
    }
    let sha = Sha256::digest(binary);
    if hex::decode(&m.sha256).ok().as_deref() != Some(sha.as_slice()) {
        return Err(ReleaseError::HashMismatch);
    }
    let key = VerifyingKey::from_bytes(pubkey).map_err(|_| ReleaseError::BadSignature)?;
    let sig: [u8; 64] = hex::decode(&m.signature)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or(ReleaseError::BadSignature)?;
    key.verify(
        &message(&sha, &m.version, &m.os, &m.arch),
        &Signature::from_bytes(&sig),
    )
    .map_err(|_| ReleaseError::BadSignature)?;
    let (offered, cur) = (
        Version::parse(&m.version).ok_or(ReleaseError::BadManifest)?,
        Version::parse(current).ok_or(ReleaseError::BadManifest)?,
    );
    if offered <= cur {
        return Err(ReleaseError::NotNewer {
            offered: m.version.clone(),
            current: current.into(),
        });
    }
    Ok(())
}

const ROTATION_TAG: &[u8] = b"hiver-key-rotation-v1\0";

/// "From now on, trust `new_key`." Signed by the key that is trusted when it is applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rotation {
    /// 64 hex characters (Ed25519 public key).
    pub new_key: String,
    /// 128 hex characters.
    pub signature: String,
}

fn rotation_message(new_key: &[u8; 32]) -> Vec<u8> {
    [ROTATION_TAG, new_key].concat()
}

pub fn sign_rotation(old: &SigningKey, new_key: &[u8; 32]) -> Rotation {
    Rotation {
        new_key: hex::encode(new_key),
        signature: hex::encode(old.sign(&rotation_message(new_key)).to_bytes()),
    }
}

/// Walk the chain from the key built into the agent. A step counts only if the key trusted so far
/// signed it; any other entry (forged, out of order, garbage) is skipped, so the server cannot
/// move the agent to a key it did not get from the real owner.
pub fn resolve_key(root: &[u8; 32], chain: &[Rotation]) -> [u8; 32] {
    let mut cur = *root;
    // Longer than any real chain; bounds the work an oversized list can cause.
    for r in chain.iter().take(64) {
        let (Some(new), Some(sig)) = (
            hex::decode(&r.new_key)
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b).ok()),
            hex::decode(&r.signature)
                .ok()
                .and_then(|b| <[u8; 64]>::try_from(b).ok()),
        ) else {
            continue;
        };
        let ok = VerifyingKey::from_bytes(&cur)
            .and_then(|k| k.verify(&rotation_message(&new), &Signature::from_bytes(&sig)))
            .is_ok();
        // A key must be a valid curve point to be used later.
        if ok && VerifyingKey::from_bytes(&new).is_ok() {
            cur = new;
        }
    }
    cur
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }
    fn pubkey(n: u8) -> [u8; 32] {
        key(n).verifying_key().to_bytes()
    }
    const BIN: &[u8] = b"\x7fELF pretend binary";

    #[test]
    fn good_release_verifies() {
        let m = sign(&key(1), BIN, "0.2.0", "linux", "x86_64").unwrap();
        assert_eq!(
            verify(&pubkey(1), &m, BIN, "linux", "x86_64", "0.1.0"),
            Ok(())
        );
    }

    #[test]
    fn every_kind_of_tampering_is_rejected() {
        let m = sign(&key(1), BIN, "0.2.0", "linux", "x86_64").unwrap();
        let v = |m: &Manifest, bin: &[u8], pk: [u8; 32]| {
            verify(&pk, m, bin, "linux", "x86_64", "0.1.0")
        };
        assert_eq!(
            v(&m, b"other bytes", pubkey(1)),
            Err(ReleaseError::HashMismatch),
            "binary changed"
        );
        assert_eq!(
            v(&m, BIN, pubkey(2)),
            Err(ReleaseError::BadSignature),
            "signed by another key"
        );
        let mut t = m.clone();
        t.version = "9.9.9".into();
        assert_eq!(
            v(&t, BIN, pubkey(1)),
            Err(ReleaseError::BadSignature),
            "version edited"
        );
        let mut t = m.clone();
        t.signature = "00".repeat(64);
        assert_eq!(
            v(&t, BIN, pubkey(1)),
            Err(ReleaseError::BadSignature),
            "zero signature"
        );
        let mut t = m.clone();
        t.signature = String::new();
        assert_eq!(
            v(&t, BIN, pubkey(1)),
            Err(ReleaseError::BadSignature),
            "unsigned"
        );
        // Hash replaced to match a different binary, signature kept: still bad.
        let mut t = m;
        t.sha256 = hex::encode(Sha256::digest(b"other bytes"));
        assert_eq!(
            v(&t, b"other bytes", pubkey(1)),
            Err(ReleaseError::BadSignature)
        );
    }

    #[test]
    fn wrong_target_is_rejected_even_if_signed() {
        let m = sign(&key(1), BIN, "0.2.0", "windows", "x86_64").unwrap();
        assert!(matches!(
            verify(&pubkey(1), &m, BIN, "linux", "x86_64", "0.1.0"),
            Err(ReleaseError::WrongTarget(_))
        ));
        // Re-labelling a Windows build as Linux breaks the signature.
        let mut t = m;
        t.os = "linux".into();
        assert_eq!(
            verify(&pubkey(1), &t, BIN, "linux", "x86_64", "0.1.0"),
            Err(ReleaseError::BadSignature)
        );
    }

    #[test]
    fn downgrade_and_same_version_are_rejected() {
        for (offered, current, ok) in [
            ("0.2.0", "0.1.9", true),
            ("0.10.0", "0.9.0", true),
            ("1.0.0", "0.99.99", true),
            ("0.1.0", "0.2.0", false),
            ("0.2.0", "0.2.0", false),
            ("0.9.0", "0.10.0", false),
        ] {
            let m = sign(&key(1), BIN, offered, "linux", "x86_64").unwrap();
            assert_eq!(
                verify(&pubkey(1), &m, BIN, "linux", "x86_64", current).is_ok(),
                ok,
                "{offered} over {current}"
            );
        }
    }

    #[test]
    fn versions_are_strict() {
        assert_eq!(Version::parse("1.2.3"), Some(Version(1, 2, 3)));
        for bad in [
            "",
            "1.2",
            "1.2.3.4",
            "v1.2.3",
            "1.2.3-rc1",
            "01.2.3",
            "1..3",
            "1.2.+3",
            "-1.2.3",
            "1.2.3 ",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
        assert!(
            Version::parse("0.10.0") > Version::parse("0.9.0"),
            "numeric, not text, order"
        );
    }

    #[test]
    fn rotation_chain_follows_only_valid_steps() {
        let (r1, r2, r3) = (
            sign_rotation(&key(1), &pubkey(2)),
            sign_rotation(&key(2), &pubkey(3)),
            sign_rotation(&key(1), &pubkey(9)),
        );
        assert_eq!(resolve_key(&pubkey(1), &[]), pubkey(1));
        assert_eq!(
            resolve_key(&pubkey(1), std::slice::from_ref(&r1)),
            pubkey(2)
        );
        assert_eq!(
            resolve_key(&pubkey(1), &[r1.clone(), r2.clone()]),
            pubkey(3)
        );
        // Step 2 before step 1: signed by a key not trusted yet, skipped; then step 1 applies.
        assert_eq!(
            resolve_key(&pubkey(1), &[r2.clone(), r1.clone()]),
            pubkey(2)
        );
        // The old key can no longer rotate once the chain moved on.
        assert_eq!(resolve_key(&pubkey(1), &[r1.clone(), r3]), pubkey(2));
        // Forged: signed by a stranger, or garbage.
        let forged = sign_rotation(&key(7), &pubkey(8));
        let junk = Rotation {
            new_key: "zz".into(),
            signature: "00".into(),
        };
        assert_eq!(resolve_key(&pubkey(1), &[forged, junk]), pubkey(1));
        // A release signed by the new key verifies only against the resolved key.
        let m = sign(&key(2), BIN, "0.2.0", "linux", "x86_64").unwrap();
        assert!(verify(&pubkey(1), &m, BIN, "linux", "x86_64", "0.1.0").is_err());
        assert!(
            verify(
                &resolve_key(&pubkey(1), &[r1]),
                &m,
                BIN,
                "linux",
                "x86_64",
                "0.1.0"
            )
            .is_ok()
        );
    }
}
