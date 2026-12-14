//! Model files: download from an allow-listed host, verify, store by content hash.
//! The allow-list is local config. A compromised server cannot point the agent anywhere else.

use std::path::{Path, PathBuf};

use futures_util::StreamExt;
use reqwest::{Url, redirect};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("host {0} is not in the allow-list")]
    HostNotAllowed(String),
    #[error("bad model url")]
    BadUrl,
    #[error("download failed: {0}")]
    Download(String),
    #[error("size mismatch: expected {expected}, got {got}")]
    Size { expected: u64, got: u64 },
    #[error("sha256 mismatch; file deleted")]
    Hash,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
    hosts: Vec<String>,
}

/// https, no credentials, host on the list. Plain http only for loopback hosts that are on the list (tests, local mirrors).
fn check(url: &Url, hosts: &[String]) -> Result<(), StoreError> {
    let host = url
        .host_str()
        .ok_or(StoreError::BadUrl)?
        .to_ascii_lowercase();
    let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]");
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(StoreError::BadUrl);
    }
    if !hosts.contains(&host) {
        return Err(StoreError::HostNotAllowed(host));
    }
    Ok(())
}

impl Store {
    pub fn new(dir: PathBuf, hosts: Vec<String>) -> Self {
        Self { dir, hosts }
    }

    pub fn path_for(&self, sha256_hex: &str) -> PathBuf {
        self.dir.join(format!("{sha256_hex}.gguf"))
    }

    /// Returns the verified file, downloading it if missing. A file already on disk is hashed again:
    /// if it changed since it was stored it is deleted and fetched anew.
    pub async fn ensure(
        &self,
        url: &str,
        sha256_hex: &str,
        size: u64,
    ) -> Result<PathBuf, StoreError> {
        if sha256_hex.len() != 64 || !sha256_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StoreError::BadUrl);
        }
        let sha256_hex = sha256_hex.to_ascii_lowercase();
        let url = Url::parse(url).map_err(|_| StoreError::BadUrl)?;
        check(&url, &self.hosts)?; // refuse before touching the disk or the network
        let dest = self.path_for(&sha256_hex);
        if tokio::fs::metadata(&dest).await.is_ok() {
            if file_sha256(&dest).await.is_ok_and(|h| h == sha256_hex) {
                return Ok(dest);
            }
            tracing::warn!(file = %dest.display(), "stored model does not match its hash; deleting");
            tokio::fs::remove_file(&dest).await?;
        }
        tokio::fs::create_dir_all(&self.dir).await?;
        let tmp = self.dir.join(format!("{sha256_hex}.part"));
        let res = self.download(&url, &tmp, &sha256_hex, size).await;
        if res.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await; // never keep a bad file
            return res.map(|()| dest);
        }
        tokio::fs::rename(&tmp, &dest).await?;
        Ok(dest)
    }

    async fn download(
        &self,
        url: &Url,
        tmp: &Path,
        want_sha: &str,
        size: u64,
    ) -> Result<(), StoreError> {
        let hosts = self.hosts.clone();
        // Every redirect hop must pass the same check (Hugging Face redirects to a CDN host).
        let policy = redirect::Policy::custom(move |a| {
            if a.previous().len() > 4 || check(a.url(), &hosts).is_err() {
                a.error("redirect target not allowed")
            } else {
                a.follow()
            }
        });
        let http = reqwest::Client::builder()
            .redirect(policy)
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| StoreError::Download(e.to_string()))?;
        let resp = http
            .get(url.clone())
            .send()
            .await
            .map_err(|e| StoreError::Download(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(StoreError::Download(format!("status {}", resp.status())));
        }
        if resp.content_length().is_some_and(|l| l != size) {
            return Err(StoreError::Size {
                expected: size,
                got: resp.content_length().unwrap_or(0),
            });
        }
        let mut file = tokio::fs::File::create(tmp).await?;
        let (mut hash, mut got) = (Sha256::new(), 0u64);
        let mut body = resp.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| StoreError::Download(e.to_string()))?;
            got += chunk.len() as u64;
            if got > size {
                return Err(StoreError::Size {
                    expected: size,
                    got,
                });
            }
            hash.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        if got != size {
            return Err(StoreError::Size {
                expected: size,
                got,
            });
        }
        if hex::encode(hash.finalize()) != want_sha {
            return Err(StoreError::Hash);
        }
        Ok(())
    }
}

async fn file_sha256(p: &Path) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(p).await?;
    let (mut h, mut buf) = (Sha256::new(), vec![0u8; 1 << 20]);
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            return Ok(hex::encode(h.finalize()));
        }
        h.update(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(h: &[&str]) -> Vec<String> {
        h.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn url_rules() {
        let ok = hosts(&["huggingface.co", "127.0.0.1"]);
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(check(&u("https://huggingface.co/a.gguf"), &ok).is_ok());
        assert!(matches!(
            check(&u("https://evil.example/a.gguf"), &ok),
            Err(StoreError::HostNotAllowed(_))
        ));
        assert!(
            matches!(
                check(&u("http://huggingface.co/a.gguf"), &ok),
                Err(StoreError::BadUrl)
            ),
            "http only for loopback"
        );
        assert!(check(&u("http://127.0.0.1:9/a.gguf"), &ok).is_ok());
        assert!(matches!(
            check(&u("https://user:pw@huggingface.co/a"), &ok),
            Err(StoreError::BadUrl)
        ));
        // Sub-domains are not implied by the list.
        assert!(check(&u("https://cdn.huggingface.co/a"), &ok).is_err());
    }
}
