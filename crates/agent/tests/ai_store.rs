//! Model download rules: allow-list, redirects, size, SHA-256, tamper handling.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    extract::State,
    http::header,
    response::{IntoResponse, Redirect},
    routing::get,
};
use hiver_agent::ai::store::{Store, StoreError};
use sha2::{Digest, Sha256};

const DATA: &[u8] = b"pretend this is a gguf file";

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

#[derive(Clone, Default)]
struct Hits(Arc<AtomicUsize>);

/// Serves /f (the data), /big (too many bytes), /r (redirect to localhost, which is not on the list).
async fn serve() -> (String, Hits) {
    let hits = Hits::default();
    let app = Router::new()
        .route(
            "/f",
            get(|State(h): State<Hits>| async move {
                h.0.fetch_add(1, Ordering::SeqCst);
                (
                    [(header::CONTENT_TYPE, "application/octet-stream")],
                    DATA.to_vec(),
                )
            }),
        )
        .route("/big", get(|| async { vec![7u8; DATA.len() + 10] }))
        .route(
            "/r",
            get(|req: axum::extract::Request| async move {
                let port = req
                    .headers()
                    .get("host")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|h| h.rsplit(':').next())
                    .unwrap_or("0")
                    .to_owned();
                Redirect::temporary(&format!("http://localhost:{port}/f")).into_response()
            }),
        )
        .with_state(hits.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (base, hits)
}

fn store(dir: &std::path::Path, hosts: &[&str]) -> Store {
    Store::new(
        dir.to_path_buf(),
        hosts.iter().map(|s| (*s).to_owned()).collect(),
    )
}

fn leftovers(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn good_download_is_stored_by_hash_and_reused() {
    let (base, hits) = serve().await;
    let dir = tempdir("good");
    let s = store(&dir, &["127.0.0.1"]);
    let p = s
        .ensure(&format!("{base}/f"), &sha(DATA), DATA.len() as u64)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), DATA);
    assert_eq!(
        p.file_name().unwrap().to_string_lossy(),
        format!("{}.gguf", sha(DATA))
    );
    s.ensure(&format!("{base}/f"), &sha(DATA), DATA.len() as u64)
        .await
        .unwrap();
    assert_eq!(
        hits.0.load(Ordering::SeqCst),
        1,
        "second call must not download again"
    );
}

#[tokio::test]
async fn wrong_sha256_is_rejected_and_deleted() {
    let (base, _) = serve().await;
    let dir = tempdir("sha");
    let r = store(&dir, &["127.0.0.1"])
        .ensure(
            &format!("{base}/f"),
            &sha(b"something else"),
            DATA.len() as u64,
        )
        .await;
    assert!(matches!(r, Err(StoreError::Hash)), "{r:?}");
    assert!(
        leftovers(&dir).is_empty(),
        "no partial or final file may stay: {:?}",
        leftovers(&dir)
    );
}

#[tokio::test]
async fn too_many_bytes_is_rejected_and_deleted() {
    let (base, _) = serve().await;
    let dir = tempdir("size");
    let r = store(&dir, &["127.0.0.1"])
        .ensure(&format!("{base}/big"), &sha(DATA), DATA.len() as u64)
        .await;
    assert!(matches!(r, Err(StoreError::Size { .. })), "{r:?}");
    assert!(leftovers(&dir).is_empty());
}

#[tokio::test]
async fn host_outside_the_allow_list_is_refused_before_any_io() {
    let dir = tempdir("host");
    let s = store(&dir, &["huggingface.co"]);
    for url in [
        "https://evil.example/m.gguf",
        "http://127.0.0.1:1/m.gguf",
        "http://huggingface.co/m.gguf",
        "https://huggingface.co.evil.example/m.gguf",
    ] {
        let r = s.ensure(url, &sha(DATA), 10).await;
        assert!(
            matches!(r, Err(StoreError::HostNotAllowed(_) | StoreError::BadUrl)),
            "{url}: {r:?}"
        );
    }
    assert!(!dir.exists(), "refusal must not create the directory");
}

#[tokio::test]
async fn redirect_to_an_unlisted_host_is_refused() {
    let (base, hits) = serve().await;
    let dir = tempdir("redir");
    let r = store(&dir, &["127.0.0.1"])
        .ensure(&format!("{base}/r"), &sha(DATA), DATA.len() as u64)
        .await;
    assert!(matches!(r, Err(StoreError::Download(_))), "{r:?}");
    assert_eq!(
        hits.0.load(Ordering::SeqCst),
        0,
        "the redirect target must never be requested"
    );
    assert!(leftovers(&dir).is_empty());
}

#[tokio::test]
async fn a_stored_file_changed_on_disk_is_deleted_and_fetched_again() {
    let (base, hits) = serve().await;
    let dir = tempdir("tamper");
    let s = store(&dir, &["127.0.0.1"]);
    let p = s
        .ensure(&format!("{base}/f"), &sha(DATA), DATA.len() as u64)
        .await
        .unwrap();
    std::fs::write(&p, b"tampered, same size!!!!!!!!").unwrap();
    s.ensure(&format!("{base}/f"), &sha(DATA), DATA.len() as u64)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), DATA);
    assert_eq!(hits.0.load(Ordering::SeqCst), 2);
}

fn tempdir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("hiver-store-{name}-{}", uuid::Uuid::new_v4()));
    let _ = std::fs::remove_dir_all(&d);
    d
}
