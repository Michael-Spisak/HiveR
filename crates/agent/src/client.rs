//! HTTP client for `/v1/agent`.

use std::time::Duration;

use futures_util::StreamExt;
use hiver_core::api::agent::{
    BlobCreated, ClaimRequest, ClaimResponse, CompleteRequest, FailRequest, FailResponse,
    HeartbeatRequest, HeartbeatResponse, InputBlob, RegisterRequest, RegisterResponse,
};
use reqwest::StatusCode;
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The server no longer honors this lease (409). Drop the work.
    #[error("lease lost")]
    LeaseLost,
    /// 401 or 403: the node token or Access token was revoked or is wrong. Retrying will not help.
    #[error("credentials rejected by the server")]
    Unauthorized,
    #[error("server returned {0}")]
    Status(StatusCode),
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("blob transfer failed: {0}")]
    Blob(String),
}

/// A release as the server offers it. Nothing here is trusted yet.
pub struct Fetched {
    pub manifest: hiver_core::release::Manifest,
    pub bytes: Vec<u8>,
    pub rotations: Vec<hiver_core::release::Rotation>,
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    headers: reqwest::header::HeaderMap,
}

impl Client {
    pub fn new(
        base: &str,
        access_client_id: &str,
        access_client_secret: &str,
        node_token: &str,
    ) -> Result<Self, ClientError> {
        use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
        let bad = |_| ClientError::Blob("credential is not a valid header value".into());
        let mut headers = HeaderMap::new();
        headers.insert(
            "cf-access-client-id",
            HeaderValue::from_str(access_client_id).map_err(bad)?,
        );
        let mut secret = HeaderValue::from_str(access_client_secret).map_err(bad)?;
        secret.set_sensitive(true);
        headers.insert("cf-access-client-secret", secret);
        let mut bearer = HeaderValue::from_str(&format!("Bearer {node_token}")).map_err(bad)?;
        bearer.set_sensitive(true);
        headers.insert(AUTHORIZATION, bearer);

        // Claim long-polls up to 25 s, so the request timeout sits above that.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(45))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            http,
            base: base.trim_end_matches('/').to_owned(),
            headers,
        })
    }

    async fn post<B: Serialize, R: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<R, ClientError> {
        let resp = self
            .http
            .post(format!("{}/v1/agent{path}", self.base))
            .headers(self.headers.clone())
            .json(body)
            .send()
            .await?;
        match resp.status() {
            s if s.is_success() => Ok(resp.json().await?),
            StatusCode::CONFLICT => Err(ClientError::LeaseLost),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(ClientError::Unauthorized),
            s => Err(ClientError::Status(s)),
        }
    }

    pub async fn register(&self, req: &RegisterRequest) -> Result<RegisterResponse, ClientError> {
        self.post("/register", req).await
    }

    /// Download an input blob to `dest`. The hash and size must match what the server announced.
    pub async fn download_input(
        &self,
        job: Uuid,
        lease: Uuid,
        blob: &InputBlob,
        dest: &std::path::Path,
    ) -> Result<(), ClientError> {
        let fail = |m: &str| ClientError::Blob(m.to_owned());
        let resp = self
            .http
            .get(format!(
                "{}/v1/agent/jobs/{job}/inputs/{}",
                self.base, blob.blob_id
            ))
            .headers(self.headers.clone())
            .header("x-lease-token", lease.to_string())
            .send()
            .await?;
        match resp.status() {
            s if s.is_success() => {}
            StatusCode::CONFLICT => return Err(ClientError::LeaseLost),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(ClientError::Unauthorized);
            }
            s => return Err(ClientError::Status(s)),
        }
        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|e| ClientError::Blob(e.to_string()))?;
        let (mut hash, mut size) = (Sha256::new(), 0i64);
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            size += i64::try_from(chunk.len()).unwrap_or(i64::MAX);
            if size > blob.size {
                return Err(fail("input larger than announced"));
            }
            hash.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| ClientError::Blob(e.to_string()))?;
        }
        file.flush()
            .await
            .map_err(|e| ClientError::Blob(e.to_string()))?;
        if size != blob.size || hex::encode(hash.finalize()) != blob.sha256 {
            return Err(fail("input hash mismatch"));
        }
        Ok(())
    }

    pub async fn upload_output(
        &self,
        job: Uuid,
        lease: Uuid,
        path: &std::path::Path,
        size: u64,
    ) -> Result<BlobCreated, ClientError> {
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| ClientError::Blob(e.to_string()))?;
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
        let resp = self
            .http
            .post(format!("{}/v1/agent/jobs/{job}/blobs", self.base))
            .headers(self.headers.clone())
            .header("x-lease-token", lease.to_string())
            .header("content-length", size)
            .body(body)
            .send()
            .await?;
        match resp.status() {
            s if s.is_success() => Ok(resp.json().await?),
            StatusCode::CONFLICT => Err(ClientError::LeaseLost),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(ClientError::Unauthorized),
            s => Err(ClientError::Status(s)),
        }
    }

    /// Upgrade request for the node socket, with the same credentials as every other call.
    pub fn ws_request(&self) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, String> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let url = format!("{}/v1/agent/ws", self.base.replacen("http", "ws", 1));
        let mut req = url.into_client_request().map_err(|e| e.to_string())?;
        req.headers_mut().extend(self.headers.clone());
        Ok(req)
    }

    /// 204 means the server's gate is closed (window, pause or drain): no jobs.
    pub async fn ack(
        &self,
        cmd: Uuid,
        state: &str,
        result: Option<serde_json::Value>,
    ) -> Result<(), ClientError> {
        let body = hiver_core::api::cmd::AckRequest {
            state: state.into(),
            result,
        };
        self.post::<_, serde_json::Value>(&format!("/commands/{cmd}/ack"), &body)
            .await
            .map(|_| ())
    }

    /// Newest release for this machine and its file, or `None` if nothing is published.
    pub async fn fetch_release(
        &self,
        os: &str,
        arch: &str,
    ) -> Result<Option<Fetched>, ClientError> {
        const MAX: usize = 64 * 1024 * 1024;
        let get = |path: String| {
            self.http
                .get(format!("{}{path}", self.base))
                .headers(self.headers.clone())
                .timeout(Duration::from_secs(600))
                .send()
        };
        let resp = get(format!("/v1/agent/release/latest?os={os}&arch={arch}")).await?;
        match resp.status() {
            StatusCode::NOT_FOUND => return Ok(None),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(ClientError::Unauthorized);
            }
            s if !s.is_success() => return Err(ClientError::Status(s)),
            _ => {}
        }
        let v: serde_json::Value = resp.json().await?;
        let manifest: hiver_core::release::Manifest = serde_json::from_value(v["manifest"].clone())
            .map_err(|_| ClientError::Blob("bad manifest".into()))?;
        let path = v["download"]
            .as_str()
            .filter(|p| p.starts_with("/v1/agent/release/"))
            .ok_or_else(|| ClientError::Blob("bad download path".into()))?;
        let resp = get(path.to_owned()).await?;
        if !resp.status().is_success() {
            return Err(ClientError::Status(resp.status()));
        }
        let mut body = resp.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            bytes.extend_from_slice(&chunk?);
            if bytes.len() > MAX {
                return Err(ClientError::Blob("release is too large".into()));
            }
        }
        let rotations = serde_json::from_value(v["rotations"].clone()).unwrap_or_default();
        Ok(Some(Fetched {
            manifest,
            bytes,
            rotations,
        }))
    }

    pub async fn claim(&self, req: &ClaimRequest) -> Result<ClaimResponse, ClientError> {
        let resp = self
            .http
            .post(format!("{}/v1/agent/claim", self.base))
            .headers(self.headers.clone())
            .json(req)
            .send()
            .await?;
        match resp.status() {
            StatusCode::NO_CONTENT => Ok(ClaimResponse { jobs: vec![] }),
            s if s.is_success() => Ok(resp.json().await?),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(ClientError::Unauthorized),
            s => Err(ClientError::Status(s)),
        }
    }

    pub async fn heartbeat(
        &self,
        req: &HeartbeatRequest,
    ) -> Result<HeartbeatResponse, ClientError> {
        self.post("/heartbeat", req).await
    }

    pub async fn complete(&self, job: Uuid, req: &CompleteRequest) -> Result<(), ClientError> {
        self.post::<_, serde_json::Value>(&format!("/jobs/{job}/complete"), req)
            .await
            .map(|_| ())
    }

    pub async fn fail(&self, job: Uuid, req: &FailRequest) -> Result<FailResponse, ClientError> {
        self.post(&format!("/jobs/{job}/fail"), req).await
    }
}
