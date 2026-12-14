//! Blob store on local disk. Names are generated here, never taken from a request.
//!
//! Files are encrypted: a 19-byte random nonce prefix, then 64 KiB chunks, each sealed with
//! XChaCha20-Poly1305. A chunk's nonce is prefix, counter and a last-chunk flag, so reordering
//! and truncation fail to decrypt. The blob id is authenticated, so files cannot be swapped.

use std::path::PathBuf;

use bytes::Bytes;
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use futures_util::{Stream, StreamExt};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const CHUNK: usize = 64 * 1024;
const TAG: usize = 16;
const PREFIX: usize = 19;

fn nonce(prefix: &[u8; PREFIX], counter: u32, last: bool) -> XNonce {
    let mut n = [0u8; 24];
    n[..PREFIX].copy_from_slice(prefix);
    n[PREFIX..23].copy_from_slice(&counter.to_be_bytes());
    n[23] = u8::from(last);
    n.into()
}

fn corrupt() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "blob does not decrypt")
}

struct Sealer {
    cipher: XChaCha20Poly1305,
    aad: String,
    prefix: [u8; PREFIX],
    counter: u32,
}

impl Sealer {
    fn seal(&mut self, plain: &[u8], last: bool) -> std::io::Result<Vec<u8>> {
        let n = nonce(&self.prefix, self.counter, last);
        self.counter = self.counter.checked_add(1).ok_or_else(corrupt)?;
        let p = Payload {
            msg: plain,
            aad: self.aad.as_bytes(),
        };
        self.cipher.encrypt(&n, p).map_err(|_| corrupt())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("blob too large")]
    TooLarge,
    #[error("upload interrupted")]
    Interrupted,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug)]
pub struct Stored {
    pub id: Uuid,
    pub rel_path: String,
    pub size: i64,
    pub sha256: Vec<u8>,
}

pub struct BlobStore {
    root: PathBuf,
    cipher: XChaCha20Poly1305,
    pub max_bytes: u64,
}

impl BlobStore {
    pub async fn new(
        root: PathBuf,
        max_bytes: u64,
        master_key: &[u8; 32],
    ) -> std::io::Result<Self> {
        tokio::fs::create_dir_all(root.join("tmp")).await?;
        let mut m = <Hmac<Sha256> as hmac::KeyInit>::new_from_slice(master_key)
            .expect("hmac takes any key length");
        m.update(b"hiver-blob-v1");
        let key: [u8; 32] = m.finalize().into_bytes().into();
        Ok(Self {
            root,
            cipher: XChaCha20Poly1305::new(&key.into()),
            max_bytes,
        })
    }

    /// Stream to a temp file, hashing and counting. Over the limit: delete and fail.
    pub async fn write<S, E>(&self, mut body: S) -> Result<Stored, BlobError>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin,
    {
        let id = Uuid::new_v4();
        let tmp = self.root.join("tmp").join(id.to_string());
        let mut file = tokio::fs::File::create(&tmp).await?;
        let (mut hash, mut size) = (Sha256::new(), 0u64);
        let random = [Uuid::new_v4().into_bytes(), Uuid::new_v4().into_bytes()].concat();
        let mut prefix = [0u8; PREFIX];
        prefix.copy_from_slice(&random[..PREFIX]);
        let mut sealer = Sealer {
            cipher: self.cipher.clone(),
            aad: id.to_string(),
            prefix,
            counter: 0,
        };

        let outcome: Result<(), BlobError> = async {
            file.write_all(&prefix).await?;
            let mut buf = Vec::with_capacity(2 * CHUNK);
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|_| BlobError::Interrupted)?;
                size += chunk.len() as u64;
                if size > self.max_bytes {
                    return Err(BlobError::TooLarge);
                }
                hash.update(&chunk);
                buf.extend_from_slice(&chunk);
                // Keep at least one byte back: only the final chunk carries the last flag.
                while buf.len() > CHUNK {
                    let sealed = sealer.seal(&buf[..CHUNK], false)?;
                    file.write_all(&sealed).await?;
                    buf.drain(..CHUNK);
                }
            }
            file.write_all(&sealer.seal(&buf, true)?).await?;
            file.flush().await?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(e) = outcome {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }

        let rel_path = format!("{}/{id}", &id.to_string()[..2]);
        let dest = self.root.join(&rel_path);
        tokio::fs::create_dir_all(dest.parent().unwrap_or(&self.root)).await?;
        tokio::fs::rename(&tmp, &dest).await?;
        Ok(Stored {
            id,
            rel_path,
            size: i64::try_from(size).unwrap_or(i64::MAX),
            sha256: hash.finalize().to_vec(),
        })
    }

    /// The decrypted content. Fails at the first chunk that was changed, moved or cut off.
    pub async fn read(
        &self,
        rel_path: &str,
    ) -> std::io::Result<impl Stream<Item = std::io::Result<Bytes>> + Send + use<>> {
        let mut file = tokio::fs::File::open(self.root.join(rel_path)).await?;
        let mut prefix = [0u8; PREFIX];
        file.read_exact(&mut prefix).await?;
        let aad = rel_path.rsplit('/').next().unwrap_or_default().to_owned();
        let cipher = self.cipher.clone();
        // State: file, chunk counter, the byte read ahead to see whether a chunk is the last one.
        let start = Some((file, 0u32, Vec::new()));
        Ok(futures_util::stream::try_unfold(start, move |state| {
            let (cipher, aad) = (cipher.clone(), aad.clone());
            async move {
                let Some((mut file, counter, mut buf)) = state else {
                    return Ok(None);
                };
                let want = CHUNK + TAG + 1;
                while buf.len() < want {
                    let mut limited = (&mut file).take((want - buf.len()) as u64);
                    if limited.read_buf(&mut buf).await? == 0 {
                        break;
                    }
                }
                let last = buf.len() < want;
                let rest = buf.split_off(buf.len().min(CHUNK + TAG));
                let p = Payload {
                    msg: &buf,
                    aad: aad.as_bytes(),
                };
                let plain = cipher
                    .decrypt(&nonce(&prefix, counter, last), p)
                    .map_err(|_| corrupt())?;
                let next = (!last).then(|| (file, counter.wrapping_add(1), rest));
                Ok(Some((Bytes::from(plain), next)))
            }
        }))
    }

    pub async fn remove(&self, rel_path: &str) {
        let _ = tokio::fs::remove_file(self.root.join(rel_path)).await;
    }

    pub fn path(&self, rel_path: &str) -> PathBuf {
        self.root.join(rel_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    fn chunks(parts: &[&'static [u8]]) -> impl Stream<Item = Result<Bytes, ()>> + Unpin {
        stream::iter(
            parts
                .iter()
                .map(|p| Ok(Bytes::from_static(p)))
                .collect::<Vec<_>>(),
        )
    }

    async fn store(max: u64) -> BlobStore {
        let dir = std::env::temp_dir().join(format!("hiver-blobs-{}", Uuid::new_v4()));
        BlobStore::new(dir, max, &[7; 32]).await.unwrap()
    }

    async fn plain(s: &BlobStore, rel: &str) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut st = Box::pin(s.read(rel).await?);
        while let Some(c) = st.next().await {
            out.extend_from_slice(&c?);
        }
        Ok(out)
    }

    #[tokio::test]
    async fn encrypted_on_disk_and_any_change_is_detected() {
        let s = store(1 << 20).await;
        for len in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK] {
            let data: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect();
            let st = s
                .write(stream::iter([Ok::<_, ()>(Bytes::from(data.clone()))]))
                .await
                .unwrap();
            assert_eq!(plain(&s, &st.rel_path).await.unwrap(), data, "{len}");
            let good = tokio::fs::read(s.path(&st.rel_path)).await.unwrap();
            if len > 100 {
                assert!(!good.windows(32).any(|w| w == &data[..32]));
            }
            let mut flipped = good.clone();
            *flipped.last_mut().unwrap() ^= 1;
            let cut = good[..good.len().saturating_sub(CHUNK + TAG).max(PREFIX)].to_vec();
            for bad in [flipped, cut] {
                tokio::fs::write(s.path(&st.rel_path), bad).await.unwrap();
                assert!(plain(&s, &st.rel_path).await.is_err(), "{len}");
            }
        }
    }

    #[tokio::test]
    async fn stores_and_hashes() {
        let s = store(100).await;
        let st = s.write(chunks(&[b"hello ", b"world"])).await.unwrap();
        assert_eq!(st.size, 11);
        assert_eq!(
            hex::encode(&st.sha256),
            hex::encode(Sha256::digest(b"hello world"))
        );
        assert_eq!(plain(&s, &st.rel_path).await.unwrap(), b"hello world");
    }

    #[tokio::test]
    async fn enforces_the_size_limit_and_cleans_up() {
        let s = store(10).await;
        assert!(matches!(
            s.write(chunks(&[b"123456", b"789012"])).await,
            Err(BlobError::TooLarge)
        ));
        let mut left = tokio::fs::read_dir(s.path("tmp")).await.unwrap();
        assert!(
            left.next_entry().await.unwrap().is_none(),
            "temp file removed"
        );
    }

    #[tokio::test]
    async fn interrupted_upload_leaves_nothing() {
        let s = store(100).await;
        let bad = stream::iter(vec![Ok(Bytes::from_static(b"abc")), Err(())]);
        assert!(matches!(s.write(bad).await, Err(BlobError::Interrupted)));
        let mut left = tokio::fs::read_dir(s.path("tmp")).await.unwrap();
        assert!(left.next_entry().await.unwrap().is_none());
    }
}
