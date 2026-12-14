//! Blob store on local disk. Names are generated here, never taken from a request.

use std::path::PathBuf;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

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
    pub max_bytes: u64,
}

impl BlobStore {
    pub async fn new(root: PathBuf, max_bytes: u64) -> std::io::Result<Self> {
        tokio::fs::create_dir_all(root.join("tmp")).await?;
        Ok(Self { root, max_bytes })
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

        let outcome: Result<(), BlobError> = async {
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|_| BlobError::Interrupted)?;
                size += chunk.len() as u64;
                if size > self.max_bytes {
                    return Err(BlobError::TooLarge);
                }
                hash.update(&chunk);
                file.write_all(&chunk).await?;
            }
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

    pub async fn open(&self, rel_path: &str) -> std::io::Result<tokio::fs::File> {
        tokio::fs::File::open(self.root.join(rel_path)).await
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
        BlobStore::new(dir, max).await.unwrap()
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
        assert_eq!(
            tokio::fs::read(s.path(&st.rel_path)).await.unwrap(),
            b"hello world"
        );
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
