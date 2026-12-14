//! Encrypt small secrets at rest (webhook signing secrets). XChaCha20-Poly1305.
//! The master key lives outside the database and outside Git.

use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};

use hmac::{Hmac, Mac};
use sha2::Sha256;

const NONCE_LEN: usize = 24;

#[derive(Debug, thiserror::Error)]
#[error("decryption failed")]
pub struct DecryptError;

pub struct Crypto {
    cipher: XChaCha20Poly1305,
    csrf_key: [u8; 32],
}

impl Crypto {
    pub fn new(key: &[u8; 32]) -> Self {
        // Separate key for CSRF tokens, derived so one master key is enough.
        let mut m = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(key)
            .expect("hmac takes any key length");
        m.update(b"hiver-csrf-v1");
        let csrf_key: [u8; 32] = m.finalize().into_bytes().into();
        Self {
            cipher: XChaCha20Poly1305::new(key.into()),
            csrf_key,
        }
    }

    /// CSRF token for one admin: HMAC of their email. Stable per admin, unguessable without the key.
    pub fn csrf_token(&self, email: &str) -> String {
        let mut m = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(&self.csrf_key)
            .expect("hmac takes any key length");
        m.update(email.as_bytes());
        hex::encode(m.finalize().into_bytes())
    }

    pub fn csrf_ok(&self, email: &str, given: &str) -> bool {
        let want = self.csrf_token(email);
        bool::from(subtle::ConstantTimeEq::ct_eq(
            want.as_bytes(),
            given.as_bytes(),
        ))
    }

    /// `aad` binds the ciphertext to its owner (the app id), so rows cannot be swapped.
    pub fn encrypt(&self, plaintext: &[u8], aad: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::fill(&mut nonce);
        let ct = self
            .cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .expect("encryption of a small buffer cannot fail");
        [nonce.as_slice(), &ct].concat()
    }

    pub fn decrypt(&self, blob: &[u8], aad: &[u8]) -> Result<Vec<u8>, DecryptError> {
        if blob.len() < NONCE_LEN {
            return Err(DecryptError);
        }
        let (nonce, ct) = blob.split_at(NONCE_LEN);
        let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| DecryptError)?;
        self.cipher
            .decrypt((&nonce).into(), Payload { msg: ct, aad })
            .map_err(|_| DecryptError)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_binding() {
        let c = Crypto::new(&[7; 32]);
        let blob = c.encrypt(b"whsec_abc", b"app-1");
        assert_eq!(c.decrypt(&blob, b"app-1").unwrap(), b"whsec_abc");
        assert!(c.decrypt(&blob, b"app-2").is_err(), "wrong aad");
        assert!(
            Crypto::new(&[8; 32]).decrypt(&blob, b"app-1").is_err(),
            "wrong key"
        );
        let mut bad = blob.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(c.decrypt(&bad, b"app-1").is_err(), "tampered");
        assert!(c.decrypt(&[0; 5], b"app-1").is_err(), "short");
        assert_ne!(c.encrypt(b"x", b"a"), c.encrypt(b"x", b"a"), "fresh nonce");
    }

    #[test]
    fn csrf_tokens_bind_to_admin_and_key() {
        let c = Crypto::new(&[7; 32]);
        let t = c.csrf_token("a@example.com");
        assert!(c.csrf_ok("a@example.com", &t));
        assert!(!c.csrf_ok("b@example.com", &t));
        assert!(!c.csrf_ok("a@example.com", ""));
        assert!(!Crypto::new(&[8; 32]).csrf_ok("a@example.com", &t));
    }
}
