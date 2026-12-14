//! API keys and node tokens: `hvr_app_<8 hex>_<64 hex>` and `hvr_node_<8 hex>_<64 hex>`.
//!
//! The secret is 256 random bits. Only its SHA-256 is stored. The 8-hex prefix is a lookup
//! handle, not a secret. Servers compare hashes in constant time.

use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    App,
    Node,
}

impl KeyKind {
    const fn tag(self) -> &'static str {
        match self {
            KeyKind::App => "hvr_app_",
            KeyKind::Node => "hvr_node_",
        }
    }
}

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

pub fn generate(kind: KeyKind) -> NewKey {
    let prefix = random_hex::<4>();
    let secret = random_hex::<32>();
    NewKey {
        display: format!("{}{prefix}_{secret}", kind.tag()),
        hash: hash_secret(&secret),
        prefix,
    }
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Strict parse. Wrong kind, wrong length or upper-case hex all give `None`.
pub fn parse(kind: KeyKind, s: &str) -> Option<ParsedKey> {
    let rest = s.strip_prefix(kind.tag())?;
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
        for kind in [KeyKind::App, KeyKind::Node] {
            let k = generate(kind);
            let p = parse(kind, &k.display).unwrap();
            assert_eq!((p.prefix, p.hash), (k.prefix, k.hash));
        }
    }

    #[test]
    fn keys_are_unique_and_long() {
        let (a, b) = (generate(KeyKind::App), generate(KeyKind::App));
        assert_ne!(a.display, b.display);
        assert_eq!(a.display.len(), "hvr_app_".len() + 8 + 1 + 64);
    }

    #[test]
    fn rejects_wrong_kind_and_shapes() {
        let k = generate(KeyKind::App).display;
        assert!(parse(KeyKind::Node, &k).is_none());
        for bad in [
            "",
            "hvr_app_",
            "hvr_app_zz_zz",
            &k.to_uppercase(),
            &format!("{k}0"),
            &k[..k.len() - 1],
        ] {
            assert!(parse(KeyKind::App, bad).is_none(), "{bad}");
        }
    }
}
