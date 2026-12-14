//! Node tokens: `hvr_node_<8 hex>_<64 hex>`. Apps use SSO tokens instead.
//!
//! The secret is 256 random bits. Only its SHA-256 is stored. The 8-hex prefix is a lookup
//! handle, not a secret. Servers compare hashes in constant time.

use sha2::{Digest, Sha256};

const TAG: &str = "hvr_node_";

/// A freshly made key. `display` is shown to the admin once and never stored.
#[derive(Debug)]
pub struct NewKey {
    pub display: String,
    pub prefix: String,
    pub hash: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParsedKey {
    pub prefix: String,
    pub hash: Vec<u8>,
}

fn random_hex<const N: usize>() -> String {
    let mut b = [0u8; N];
    rand::fill(&mut b);
    hex::encode(b)
}

pub fn hash_secret(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

pub fn generate() -> NewKey {
    let prefix = random_hex::<4>();
    let secret = random_hex::<32>();
    NewKey {
        display: format!("{TAG}{prefix}_{secret}"),
        hash: hash_secret(&secret),
        prefix,
    }
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Strict parse. Wrong tag, wrong length or upper-case hex all give `None`.
pub fn parse(s: &str) -> Option<ParsedKey> {
    let rest = s.strip_prefix(TAG)?;
    let (prefix, secret) = rest.split_once('_')?;
    (is_hex(prefix, 8) && is_hex(secret, 64)).then(|| ParsedKey {
        prefix: prefix.to_owned(),
        hash: hash_secret(secret),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_key_parses_back() {
        let k = generate();
        let p = parse(&k.display).unwrap();
        assert_eq!((p.prefix, p.hash), (k.prefix, k.hash));
    }

    #[test]
    fn keys_are_unique_and_long() {
        let (a, b) = (generate(), generate());
        assert_ne!(a.display, b.display);
        assert_eq!(a.display.len(), TAG.len() + 8 + 1 + 64);
    }

    #[test]
    fn rejects_wrong_tag_and_shapes() {
        let k = generate().display;
        for bad in [
            "",
            "hvr_node_",
            "hvr_node_zz_zz",
            &k.replace("node", "app"),
            &k.to_uppercase(),
            &format!("{k}0"),
            &k[..k.len() - 1],
        ] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }
}
