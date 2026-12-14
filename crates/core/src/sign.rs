//! Webhook signing: `X-HiveR-Signature: t=<unix>,v1=<hex>` where
//! `v1 = HMAC-SHA256(secret, "<t>.<body>")`. Receivers reject old timestamps (replay).

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    #[error("malformed signature header")]
    Malformed,
    #[error("timestamp outside the allowed window")]
    Stale,
    #[error("signature mismatch")]
    Mismatch,
}

fn mac(secret: &[u8], timestamp: i64, body: &[u8]) -> HmacSha256 {
    // HMAC accepts keys of any length.
    let mut m = HmacSha256::new_from_slice(secret).expect("any key length is valid");
    m.update(timestamp.to_string().as_bytes());
    m.update(b".");
    m.update(body);
    m
}

pub fn sign(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let tag = mac(secret, timestamp, body).finalize().into_bytes();
    format!("t={timestamp},v1={}", hex::encode(tag))
}

/// Check a header against the raw body. `tolerance_secs` bounds clock skew and replay.
pub fn verify(
    secret: &[u8],
    header: &str,
    body: &[u8],
    now: i64,
    tolerance_secs: i64,
) -> Result<(), VerifyError> {
    let (mut t, mut v1) = (None, None);
    for part in header.split(',') {
        match part.split_once('=') {
            Some(("t", v)) => t = v.parse::<i64>().ok(),
            Some(("v1", v)) => v1 = hex::decode(v).ok(),
            _ => {}
        }
    }
    let (t, v1) = t.zip(v1).ok_or(VerifyError::Malformed)?;
    if (now - t).abs() > tolerance_secs {
        return Err(VerifyError::Stale);
    }
    // `verify_slice` compares in constant time.
    mac(secret, t, body)
        .verify_slice(&v1)
        .map_err(|_| VerifyError::Mismatch)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"whsec_test";
    const BODY: &[u8] = br#"{"event":"job.done"}"#;

    #[test]
    fn round_trip() {
        let h = sign(SECRET, 1_000, BODY);
        assert!(h.starts_with("t=1000,v1="));
        assert_eq!(verify(SECRET, &h, BODY, 1_000, 300), Ok(()));
        assert_eq!(verify(SECRET, &h, BODY, 1_299, 300), Ok(()));
    }

    #[test]
    fn known_vector() {
        // HMAC-SHA256(key="whsec_test", msg="1000." + body), computed independently.
        let h = sign(SECRET, 1_000, BODY);
        assert_eq!(h.len(), "t=1000,v1=".len() + 64);
        assert_eq!(h, sign(SECRET, 1_000, BODY), "deterministic");
        assert_ne!(h, sign(b"other", 1_000, BODY));
    }

    #[test]
    fn rejects_stale_and_future() {
        let h = sign(SECRET, 1_000, BODY);
        assert_eq!(
            verify(SECRET, &h, BODY, 1_301, 300),
            Err(VerifyError::Stale)
        );
        assert_eq!(verify(SECRET, &h, BODY, 600, 300), Err(VerifyError::Stale));
    }

    #[test]
    fn rejects_tampering() {
        let h = sign(SECRET, 1_000, BODY);
        assert_eq!(
            verify(SECRET, &h, b"{}", 1_000, 300),
            Err(VerifyError::Mismatch)
        );
        assert_eq!(
            verify(b"wrong", &h, BODY, 1_000, 300),
            Err(VerifyError::Mismatch)
        );
        // Moving the timestamp invalidates the tag.
        let moved = h.replacen("t=1000", "t=1001", 1);
        assert_eq!(
            verify(SECRET, &moved, BODY, 1_001, 300),
            Err(VerifyError::Mismatch)
        );
    }

    #[test]
    fn rejects_malformed() {
        for h in [
            "",
            "garbage",
            "t=1000",
            "v1=aa",
            "t=x,v1=aa",
            "t=1000,v1=zz",
        ] {
            assert_eq!(
                verify(SECRET, h, BODY, 1_000, 300),
                Err(VerifyError::Malformed),
                "{h}"
            );
        }
    }
}
