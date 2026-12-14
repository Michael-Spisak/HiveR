//! End-to-end: real Postgres, in-process server, real agent binary, real Docker.
//! Needs: `just db-up` and `just handler-build` (the `just check` recipe does both).

use std::{
    net::SocketAddr,
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderName, StatusCode},
    response::Response,
};
use hiver_agent::client::{Client, ClientError};
use hiver_core::{
    api::agent::{ClaimRequest, CompleteRequest, RegisterRequest},
    keys::{self, KeyKind},
};
use hiver_server::{
    app::router,
    queue::{Created, NewJob, create_job, reap_expired},
    testing,
};
use serde_json::json;
use sqlx::PgPool;
use tokio::process::{Child, Command};
use uuid::Uuid;

const NODE_CLIENT: &str = "node-1.access";
const NODE_SECRET: &str = "edge-secret-for-tests";
const IMAGE_TAG: &str = "hiver-handler-echo:dev";

/// A stand-in for the Cloudflare edge. It checks the Access service-token headers, strips any
/// client-supplied JWT, and adds one signed for the agent audience. Same job as the real edge.
async fn edge(State((upstream, http)): State<(String, reqwest::Client)>, req: Request) -> Response {
    let h = req.headers();
    let client = h
        .get("cf-access-client-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let ok = client
        .as_deref()
        .is_some_and(|c| c.starts_with("node-") || c.starts_with("app-"))
        && h.get("cf-access-client-secret")
            .is_some_and(|v| v == NODE_SECRET);
    if !ok {
        return Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Body::empty())
            .unwrap();
    }
    let aud = if client.as_deref().is_some_and(|c| c.starts_with("app-")) {
        testing::AUD_API
    } else {
        testing::AUD_AGENT
    };
    if req
        .headers()
        .get("upgrade")
        .is_some_and(|v| v == "websocket")
    {
        return tunnel(&upstream, aud, &client.unwrap_or_default(), req).await;
    }
    let (parts, body) = req.into_parts();
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let mut up = http.request(parts.method.clone(), format!("{upstream}{path}"));
    for (k, v) in &parts.headers {
        if !["host", "cf-access-jwt-assertion", "cf-access-client-secret"].contains(&k.as_str()) {
            up = up.header(k, v);
        }
    }
    up = up
        .header(
            "cf-access-jwt-assertion",
            testing::service_jwt(aud, &client.unwrap_or_default()),
        )
        .body(reqwest::Body::wrap_stream(body.into_data_stream()));
    let resp = up.send().await.unwrap();
    let mut out = Response::builder().status(resp.status());
    for (k, v) in resp.headers() {
        if k != HeaderName::from_static("transfer-encoding") {
            out = out.header(k, v);
        }
    }
    out.body(Body::from_stream(resp.bytes_stream())).unwrap()
}

/// WebSocket through the fake edge: check done, add the JWT, then copy bytes both ways.
async fn tunnel(upstream: &str, aud: &str, client: &str, mut req: Request) -> Response {
    use hyper_util::rt::TokioIo;
    let on_client = hyper::upgrade::on(&mut req);
    let origin = upstream.trim_start_matches("http://");
    let tcp = tokio::net::TcpStream::connect(origin).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(conn.with_upgrades());
    let mut up = hyper::Request::builder()
        .method(req.method())
        .uri(req.uri().path_and_query().map_or("/", |p| p.as_str()))
        .header("host", origin);
    for (k, v) in req.headers() {
        if !["host", "cf-access-jwt-assertion", "cf-access-client-secret"].contains(&k.as_str()) {
            up = up.header(k, v);
        }
    }
    up = up.header("cf-access-jwt-assertion", testing::service_jwt(aud, client));
    let mut resp = sender
        .send_request(up.body(Body::empty()).unwrap())
        .await
        .unwrap();
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let on_up = hyper::upgrade::on(&mut resp);
        tokio::spawn(async move {
            if let (Ok(a), Ok(b)) = (on_client.await, on_up.await) {
                let _ =
                    tokio::io::copy_bidirectional(&mut TokioIo::new(a), &mut TokioIo::new(b)).await;
            }
        });
    }
    let mut out = Response::builder().status(resp.status());
    for (k, v) in resp.headers() {
        out = out.header(k, v);
    }
    out.body(Body::empty()).unwrap()
}

/// Server, reaper and fake edge, as one in-process deployment. The address is the edge's.
async fn start_server(
    pool: PgPool,
    lease_secs: i32,
) -> (SocketAddr, [tokio::task::JoinHandle<()>; 3]) {
    let mut state = testing::state(pool.clone()).await;
    state.lease_secs = lease_secs;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = listener.local_addr().unwrap();
    let serve = tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });

    let edge_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = edge_listener.local_addr().unwrap();
    let edge_app = Router::new()
        .fallback(edge)
        .with_state((format!("http://{origin}"), reqwest::Client::new()));
    let edge_task =
        tokio::spawn(async move { axum::serve(edge_listener, edge_app).await.unwrap() });

    let reaper = tokio::spawn(async move {
        loop {
            let _ = reap_expired(&pool, 100).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    (addr, [serve, edge_task, reaper])
}

struct Env {
    pool: PgPool,
    addr: SocketAddr,
    server: [tokio::task::JoinHandle<()>; 3],
    node_token: String,
    lease_secs: i32,
    app_id: Uuid,
    node_id: Uuid,
    work: PathBuf,
}

async fn docker(args: &[&str]) -> String {
    let out = Command::new("docker")
        .args(args)
        .output()
        .await
        .expect("docker CLI");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

async fn image_id() -> String {
    let id = docker(&["image", "inspect", IMAGE_TAG, "--format", "{{.Id}}"]).await;
    assert!(
        id.starts_with("sha256:"),
        "build the handler first: just handler-build ({id:?})"
    );
    id
}

/// Start the server in-process with a short lease and a 1 s reaper.
async fn setup(pool: PgPool, lease_secs: i32, timeout_secs: i32, max_attempts: i32) -> Env {
    // Leftovers from a crashed earlier run: once per process, before any test starts a container.
    // (Per test it would kill the containers of tests running in parallel.)
    static CLEAN: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    CLEAN
        .get_or_init(|| async {
            for id in docker(&["ps", "-aq", "--filter", "label=hiver.job"])
                .await
                .split_whitespace()
            {
                docker(&["rm", "-f", id]).await;
            }
        })
        .await;
    let app_id: Uuid = sqlx::query_scalar(
        "INSERT INTO apps (name, access_client_id, allowed_job_types) VALUES ('app-a','app-a.access','{echo}') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let key = keys::generate(KeyKind::Node);
    let node_id: Uuid = sqlx::query_scalar(
        "INSERT INTO nodes (name, access_client_id, token_prefix, token_hash) VALUES ('node-1', $1, $2, $3) RETURNING id",
    )
    .bind(NODE_CLIENT)
    .bind(&key.prefix)
    .bind(&key.hash)
    .fetch_one(&pool)
    .await
    .unwrap();

    let (addr, tasks) = start_server(pool.clone(), lease_secs).await; // also syncs the job-type registry
    sqlx::query("UPDATE job_types SET image = $1, timeout_secs = $2, mem_mb = 64, cpu_millis = 500, max_attempts = $3 WHERE name = 'echo'")
        .bind(image_id().await)
        .bind(timeout_secs)
        .bind(max_attempts)
        .execute(&pool)
        .await
        .unwrap();

    let work = std::env::temp_dir().join(format!("hiver-e2e-{}", Uuid::new_v4()));
    Env {
        pool,
        server: tasks,
        node_token: key.display,
        lease_secs,
        addr,
        app_id,
        node_id,
        work,
    }
}

impl Env {
    /// Stop the server and start a new one with fresh database connections, as a restart would.
    async fn restart_server(&mut self) {
        for t in &self.server {
            t.abort();
        }
        let fresh = sqlx::postgres::PgPoolOptions::new()
            .connect_with((*self.pool.connect_options()).clone())
            .await
            .unwrap();
        let (addr, tasks) = start_server(fresh, self.lease_secs).await;
        self.addr = addr;
        self.server = tasks;
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn client(&self) -> Client {
        Client::new(&self.url(), NODE_CLIENT, NODE_SECRET, &self.node_token).unwrap()
    }

    async fn job(&self, key: &str, params: serde_json::Value) -> Uuid {
        let n = NewJob {
            app_id: self.app_id,
            job_type: "echo".into(),
            params,
            idempotency_key: key.into(),
            request_hash: key.as_bytes().to_vec(),
            priority: 5,
            inputs: vec![],
        };
        match create_job(&self.pool, n).await.unwrap() {
            Created::New(j) => j.id,
            Created::Existing(j) => j.id,
        }
    }

    /// Spawn the real agent binary. Killed when dropped.
    fn agent(&self, job_types: &str, _lease_secs: u64) -> Child {
        self.agent_for(NODE_CLIENT, &self.node_token, job_types, 2)
    }

    /// A second (or third) node: row in the database plus its token.
    async fn add_node(&self, name: &str) -> (Uuid, String, String) {
        let key = keys::generate(KeyKind::Node);
        let client = format!("{name}.access");
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO nodes (name, access_client_id, token_prefix, token_hash) VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(name)
        .bind(&client)
        .bind(&key.prefix)
        .bind(&key.hash)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        (id, client, key.display)
    }

    fn agent_for(&self, client: &str, token: &str, job_types: &str, slots: u32) -> Child {
        self.agent_with(client, token, job_types, slots, &[])
    }

    fn agent_with(
        &self,
        client: &str,
        token: &str,
        job_types: &str,
        slots: u32,
        extra: &[(&str, String)],
    ) -> Child {
        Command::new(env!("CARGO_BIN_EXE_hiver-agent"))
            .envs(extra.iter().map(|(k, v)| (*k, v.as_str())))
            .env("HIVER_SERVER_URL", self.url())
            .env("HIVER_ACCESS_CLIENT_ID", client)
            .env("HIVER_ACCESS_CLIENT_SECRET", NODE_SECRET)
            .env("HIVER_NODE_TOKEN", token)
            .env("HIVER_MAX_SLOTS", slots.to_string())
            .env("HIVER_WORK_DIR", self.work.join(client))
            .env("HIVER_JOB_TYPES", job_types)
            .env("HIVER_CLAIM_WAIT_SECS", "2")
            .env("RUST_LOG", "info")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn agent")
    }

    async fn state(&self, id: Uuid) -> String {
        sqlx::query_scalar("SELECT state FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn wait_state(&self, id: Uuid, want: &str, within: Duration) -> f64 {
        let t = Instant::now();
        loop {
            let s = self.state(id).await;
            if s == want {
                return t.elapsed().as_secs_f64();
            }
            assert!(
                t.elapsed() < within,
                "job still {s} after {within:?}, wanted {want}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

async fn job_containers(owner: Uuid) -> Vec<String> {
    let out = docker(&[
        "ps",
        "-a",
        "--filter",
        "label=hiver.job",
        "--filter",
        &format!("label=hiver.owner={owner}"),
        "--format",
        "{{.ID}}",
    ])
    .await;
    out.lines().map(str::to_owned).collect()
}

async fn wait_containers(owner: Uuid, n: usize, within: Duration) {
    let t = Instant::now();
    while job_containers(owner).await.len() != n {
        assert!(
            t.elapsed() < within,
            "expected {n} job containers, have {:?}",
            job_containers(owner).await
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// ---------------------------------------------------------------- tests
// These share one Docker daemon and the `hiver.job` label, so they run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[sqlx::test(migrations = "../../migrations")]
async fn echo_job_runs_in_a_container_and_completes(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let e = setup(pool, 30, 30, 3).await;
    let id = e.job("k1", json!({"hello": "world"})).await;
    let _agent = e.agent("echo", 30);

    e.wait_state(id, "DONE", Duration::from_secs(30)).await;
    let result: serde_json::Value = sqlx::query_scalar("SELECT result FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(result, json!({"hello": "world"}));
    wait_containers(e.node_id, 0, Duration::from_secs(5)).await;
    assert!(
        !e.work.join(format!("{id}-1")).exists(),
        "work dir should be removed"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn nonzero_exit_is_retried_with_exit_code(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let e = setup(pool, 30, 30, 3).await;
    let id = e.job("k1", json!({"exit": 3})).await;
    let _agent = e.agent("echo", 30);

    e.wait_state(id, "RETRYING", Duration::from_secs(30)).await;
    let (code, outcome, exit): (String, String, i32) = sqlx::query_as(
        "SELECT j.error_code, a.outcome, a.exit_code FROM jobs j JOIN job_attempts a ON a.job_id = j.id WHERE j.id = $1",
    )
    .bind(id)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(
        (code.as_str(), outcome.as_str(), exit),
        ("exit_code", "failed", 3)
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn job_past_its_time_limit_is_killed_and_marked_timeout(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let e = setup(pool, 30, 3, 3).await; // 3 s limit
    let id = e.job("k1", json!({"sleep": 120})).await;
    let _agent = e.agent("echo", 30);

    let took = e.wait_state(id, "RETRYING", Duration::from_secs(30)).await;
    assert!(took < 20.0, "took {took}s");
    let (code, outcome): (String, String) = sqlx::query_as(
        "SELECT j.error_code, a.outcome FROM jobs j JOIN job_attempts a ON a.job_id = j.id WHERE j.id = $1",
    )
    .bind(id)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!((code.as_str(), outcome.as_str()), ("timeout", "timeout"));
    wait_containers(e.node_id, 0, Duration::from_secs(5)).await;
}

#[sqlx::test(migrations = "../../migrations")]
async fn container_is_sandboxed(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let e = setup(pool, 30, 60, 3).await;
    e.job("k1", json!({"sleep": 60})).await;
    let _agent = e.agent("echo", 30);
    wait_containers(e.node_id, 1, Duration::from_secs(30)).await;

    let id = job_containers(e.node_id).await.remove(0);
    let fmt = "{{.HostConfig.ReadonlyRootfs}}|{{.HostConfig.NetworkMode}}|{{.HostConfig.CapDrop}}|{{.Config.User}}|{{.HostConfig.Memory}}|{{.HostConfig.MemorySwap}}|{{.HostConfig.PidsLimit}}|{{.HostConfig.SecurityOpt}}|{{.HostConfig.Privileged}}";
    let got = docker(&["inspect", &id, "--format", fmt]).await;
    assert_eq!(
        got,
        format!(
            "true|none|[ALL]|65534:65534|{0}|{0}|256|[no-new-privileges]|false",
            64 * 1024 * 1024
        )
    );
    let mounts = docker(&[
        "inspect",
        &id,
        "--format",
        "{{range .Mounts}}{{.Destination}}:{{.RW}} {{end}}",
    ])
    .await;
    assert!(
        mounts.contains("/in:false") && mounts.contains("/out:true"),
        "{mounts}"
    );
    assert!(!mounts.contains("docker.sock"));
}

#[sqlx::test(migrations = "../../migrations")]
async fn killing_the_agent_returns_the_job_and_leftover_containers_are_removed(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let e = setup(pool, 4, 600, 3).await; // 4 s lease, 1 s reaper
    let id = e.job("k1", json!({"sleep": 300})).await;
    let mut agent = e.agent("echo", 4);
    e.wait_state(id, "RUNNING", Duration::from_secs(30)).await;
    wait_containers(e.node_id, 1, Duration::from_secs(30)).await;

    agent.kill().await.unwrap(); // SIGKILL: no clean shutdown
    let took = e.wait_state(id, "PENDING", Duration::from_secs(20)).await;
    assert!(took < 12.0, "requeue took {took}s");
    let outcome: String = sqlx::query_scalar("SELECT outcome FROM job_attempts WHERE job_id = $1")
        .bind(id)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(outcome, "lease_expired");

    // The orphan is still running. A new agent removes it at startup (it claims nothing).
    assert_eq!(job_containers(e.node_id).await.len(), 1);
    let _agent2 = e.agent("no-such-type", 4);
    wait_containers(e.node_id, 0, Duration::from_secs(15)).await;
}

#[sqlx::test(migrations = "../../migrations")]
async fn late_result_from_an_old_lease_gets_409(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let e = setup(pool, 30, 60, 3).await;
    let id = e.job("k1", json!({})).await;
    let c = e.client();
    c.register(&RegisterRequest {
        agent_version: "test".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        cpu_cores: None,
        job_types: vec!["echo".into()],
    })
    .await
    .unwrap();

    let r = c
        .claim(&ClaimRequest {
            free_slots: 1,
            job_types: vec!["echo".into()],
            wait_secs: 0,
        })
        .await
        .unwrap();
    let token = r.jobs[0].lease_token;
    assert_eq!(r.jobs[0].id, id);

    // The lease runs out and the reaper requeues the job; another agent claims it.
    sqlx::query("UPDATE jobs SET lease_expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(id)
        .execute(&e.pool)
        .await
        .unwrap();
    e.wait_state(id, "PENDING", Duration::from_secs(10)).await;
    let r2 = c
        .claim(&ClaimRequest {
            free_slots: 1,
            job_types: vec!["echo".into()],
            wait_secs: 0,
        })
        .await
        .unwrap();
    assert_eq!(r2.jobs[0].attempt, 2);

    // The first agent wakes up and reports. Rejected. Nothing changes.
    let late = c
        .complete(
            id,
            &CompleteRequest {
                lease_token: token,
                result: Some(json!({"late": true})),
                output_blobs: vec![],
            },
        )
        .await;
    assert!(matches!(late, Err(ClientError::LeaseLost)), "{late:?}");
    assert_eq!(e.state(id).await, "RUNNING");
    let result: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT result FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert!(result.is_none());

    // The current lease still works.
    c.complete(
        id,
        &CompleteRequest {
            lease_token: r2.jobs[0].lease_token,
            result: Some(json!({"ok": 1})),
            output_blobs: vec![],
        },
    )
    .await
    .unwrap();
    assert_eq!(e.state(id).await, "DONE");
}

#[sqlx::test(migrations = "../../migrations")]
async fn agent_kills_the_container_when_the_server_drops_the_lease(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let e = setup(pool, 30, 600, 3).await;
    let id = e.job("k1", json!({"sleep": 300})).await;
    let _agent = e.agent("echo", 30);
    e.wait_state(id, "RUNNING", Duration::from_secs(30)).await;
    wait_containers(e.node_id, 1, Duration::from_secs(30)).await;

    // Server-side the job now has a different lease (as if it were reassigned).
    sqlx::query("UPDATE jobs SET lease_token = gen_random_uuid() WHERE id = $1")
        .bind(id)
        .execute(&e.pool)
        .await
        .unwrap();
    wait_containers(e.node_id, 0, Duration::from_secs(10)).await;
    // The agent reported nothing: the job is untouched.
    assert_eq!(e.state(id).await, "RUNNING");
}

#[sqlx::test(migrations = "../../migrations")]
async fn agent_fences_jobs_when_the_server_goes_away(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let e = setup(pool, 5, 600, 3).await;
    let id = e.job("k1", json!({"sleep": 300})).await;
    let mut agent = e.agent("echo", 5);
    e.wait_state(id, "RUNNING", Duration::from_secs(30)).await;
    wait_containers(e.node_id, 1, Duration::from_secs(30)).await;

    // Take the server away by pointing the node at a dead URL is not possible mid-run, so
    // revoke the node: every heartbeat now fails with 401, like a network cut.
    sqlx::query("UPDATE nodes SET revoked_at = now() WHERE id = $1")
        .bind(e.node_id)
        .execute(&e.pool)
        .await
        .unwrap();
    // fence_after = 0.8 * 5 s = 4 s without a good heartbeat.
    wait_containers(e.node_id, 0, Duration::from_secs(15)).await;
    let _ = agent.kill().await;
}

/// A server restart while a job waits out its backoff loses nothing: `run_at` lives in the database.
#[sqlx::test(migrations = "../../migrations")]
async fn server_restart_during_backoff_loses_nothing(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let mut e = setup(pool, 30, 30, 3).await;
    let id = e.job("k1", json!({"exit": 3})).await;
    let mut agent = e.agent("echo", 30);
    e.wait_state(id, "RETRYING", Duration::from_secs(30)).await;
    agent.kill().await.unwrap();

    let before: (i32, time::OffsetDateTime) =
        sqlx::query_as("SELECT attempt, run_at FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(before.0, 1);

    e.restart_server().await;

    let after: (i32, time::OffsetDateTime, String) =
        sqlx::query_as("SELECT attempt, run_at, state FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(
        (after.0, after.1, after.2.as_str()),
        (before.0, before.1, "RETRYING")
    );

    // The backoff elapses. A new agent talks to the new server and picks the job up as attempt 2.
    sqlx::query("UPDATE jobs SET run_at = now() WHERE id = $1")
        .bind(id)
        .execute(&e.pool)
        .await
        .unwrap();
    let _agent2 = e.agent("echo", 30);
    let t = Instant::now();
    loop {
        let attempt: i32 = sqlx::query_scalar("SELECT attempt FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&e.pool)
            .await
            .unwrap();
        if attempt == 2 {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "job was not picked up after the restart"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let attempts: i64 = sqlx::query_scalar("SELECT count(*) FROM job_attempts WHERE job_id = $1")
        .bind(id)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 2);
}

/// Two nodes share the queue. Revoking one stops it within a heartbeat and its job moves to the other.
#[sqlx::test(migrations = "../../migrations")]
async fn two_nodes_share_work_and_a_revoked_node_stops(pool: PgPool) {
    let _g = SERIAL.lock().await;
    let e = setup(pool, 4, 600, 3).await; // 4 s lease -> 1 s heartbeat
    let (id2, client2, token2) = e.add_node("node-2").await;
    let mut a1 = e.agent_for(NODE_CLIENT, &e.node_token, "echo", 1);
    let mut a2 = e.agent_for(&client2, &token2, "echo", 1);

    let jobs: Vec<Uuid> = {
        let mut v = vec![];
        for i in 0..6 {
            v.push(e.job(&format!("two-{i}"), json!({"sleep": 2})).await);
        }
        v
    };
    for j in &jobs[..4] {
        e.wait_state(*j, "DONE", Duration::from_secs(60)).await;
    }
    let nodes: Vec<Uuid> =
        sqlx::query_scalar("SELECT DISTINCT node_id FROM jobs WHERE state = 'DONE'")
            .fetch_all(&e.pool)
            .await
            .unwrap();
    assert_eq!(nodes.len(), 2, "both nodes ran jobs: {nodes:?}");
    assert!(nodes.contains(&e.node_id) && nodes.contains(&id2));

    // Revoke node 2 while it is busy. It must exit with code 78 within a few heartbeats.
    let long = e.job("long", json!({"sleep": 120})).await;
    let long2 = e.job("long2", json!({"sleep": 120})).await;
    let t = Instant::now();
    loop {
        let running: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs WHERE state = 'RUNNING' AND node_id = $1",
        )
        .bind(id2)
        .fetch_one(&e.pool)
        .await
        .unwrap();
        if running > 0 {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "node 2 never took a job"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    sqlx::query("UPDATE nodes SET revoked_at = now() WHERE id = $1")
        .bind(id2)
        .execute(&e.pool)
        .await
        .unwrap();
    let revoked_at = Instant::now();
    let status = tokio::time::timeout(Duration::from_secs(6), a2.wait())
        .await
        .expect("agent 2 exits after revocation")
        .unwrap();
    assert_eq!(status.code(), Some(78), "{status:?}");
    println!(
        "revoked agent exited after {:.1}s",
        revoked_at.elapsed().as_secs_f64()
    );

    // Its container is gone and node 1 is unaffected.
    wait_containers(e.node_id, 1, Duration::from_secs(10)).await;
    assert!(a1.try_wait().unwrap().is_none(), "node 1 keeps running");
    let _ = (long, long2);
}

// ---------------------------------------------------------------- AI through the edge

/// Stands in for llama-server: same flags, `/health`, chat completions with and without streaming.
/// Exits when its parent (the agent) is gone, since a killed agent cannot clean up its children.
const FAKE_LLAMA: &str = r#"#!/usr/bin/env python3
import json, os, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
a = sys.argv[1:]
port = int(a[a.index("--port") + 1]); key = a[a.index("--api-key") + 1]
parent = os.getppid()
def watch():
    while os.getppid() == parent: time.sleep(0.3)
    os._exit(0)
threading.Thread(target=watch, daemon=True).start()
class H(BaseHTTPRequestHandler):
    def log_message(self, *x): pass
    def ok(self): return self.headers.get("Authorization") == "Bearer " + key
    def do_GET(self):
        self.send_response(200 if self.ok() else 401); self.end_headers(); self.wfile.write(b"{}")
    def do_POST(self):
        if not self.ok(): self.send_response(401); self.end_headers(); return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if body.get("stream"):
            self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.end_headers()
            for t in ["Hel", "lo ", "world"]:
                self.wfile.write(("data: " + json.dumps({"choices": [{"delta": {"content": t}}]}) + "\n\n").encode()); self.wfile.flush(); time.sleep(0.05)
            self.wfile.write(b"data: [DONE]\n\n")
        else:
            out = json.dumps({"choices": [{"message": {"role": "assistant", "content": "Hello world"}}]}).encode()
            self.send_response(200); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(out)
ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
"#;

#[sqlx::test(migrations = "../../migrations")]
async fn chat_streams_end_to_end_through_the_edge_and_503_when_the_node_goes(pool: PgPool) {
    use sha2::{Digest, Sha256};
    let e = setup(pool, 4, 600, 3).await;
    let dir = std::env::temp_dir().join(format!("hiver-ai-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let llama = dir.join("llama-server");
    std::fs::write(&llama, FAKE_LLAMA).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&llama, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Model file server (plain http on loopback; the agent allows that only for loopback hosts).
    let data = b"fake model bytes".to_vec();
    let served = data.clone();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let file_url = format!("http://127.0.0.1:{}/m.gguf", l.local_addr().unwrap().port());
    tokio::spawn(async move {
        let app = Router::new().route(
            "/m.gguf",
            axum::routing::get(move || {
                let d = served.clone();
                async move { d }
            }),
        );
        axum::serve(l, app).await.unwrap()
    });
    // The column only allows https; this test serves over loopback http.
    sqlx::query("ALTER TABLE models DROP CONSTRAINT models_file_url_check")
        .execute(&e.pool)
        .await
        .unwrap();
    let model: Uuid = sqlx::query_scalar(
        "INSERT INTO models (name, kind, file_url, source_host, sha256, size_bytes, n_layers, kv_bytes_per_token, license) \
         VALUES ('fake-1b', 'chat', $1, '127.0.0.1', $2, $3, 4, 1000, 'test') RETURNING id",
    )
    .bind(&file_url)
    .bind(Sha256::digest(&data).to_vec())
    .bind(data.len() as i64)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO model_placements (model_id, node_id, ctx_size) VALUES ($1, $2, 512)")
        .bind(model)
        .bind(e.node_id)
        .execute(&e.pool)
        .await
        .unwrap();

    // The app: AI on, one key.
    let ak = keys::generate(KeyKind::App);
    sqlx::query("UPDATE apps SET ai_enabled = true WHERE id = $1")
        .bind(e.app_id)
        .execute(&e.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO app_keys (app_id, prefix, key_hash) VALUES ($1, $2, $3)")
        .bind(e.app_id)
        .bind(&ak.prefix)
        .bind(&ak.hash)
        .execute(&e.pool)
        .await
        .unwrap();
    let chat = |stream: bool| {
        reqwest::Client::new()
            .post(format!("{}/v1/ai/chat/completions", e.url()))
            .header("cf-access-client-id", "app-a.access")
            .header("cf-access-client-secret", NODE_SECRET)
            .bearer_auth(&ak.display)
            .json(&json!({"model":"fake-1b","messages":[{"role":"user","content":"hi"}],"stream":stream}))
            .send()
    };

    assert_eq!(chat(false).await.unwrap().status(), 503, "no node yet");

    let agent = e.agent_with(
        NODE_CLIENT,
        &e.node_token,
        "echo",
        1,
        &[
            ("HIVER_MODEL_HOSTS", "127.0.0.1".into()),
            ("HIVER_LLAMA_BIN", llama.to_string_lossy().into_owned()),
            (
                "HIVER_MODELS_DIR",
                dir.join("models").to_string_lossy().into_owned(),
            ),
        ],
    );
    let t = Instant::now();
    let state = loop {
        let s: String = sqlx::query_scalar("SELECT actual_state FROM model_placements")
            .fetch_one(&e.pool)
            .await
            .unwrap();
        if s == "loaded" || t.elapsed() > Duration::from_secs(40) {
            break s;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    assert_eq!(state, "loaded");
    // The socket reports the model a moment before or after the heartbeat does.
    let mut resp = chat(true).await.unwrap();
    for _ in 0..20 {
        if resp.status() != 503 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        resp = chat(true).await.unwrap();
    }
    assert_eq!(resp.status(), 200);
    let sse = resp.text().await.unwrap();
    for part in ["Hel", "lo ", "world", "data: [DONE]"] {
        assert!(sse.contains(part), "{part} missing in {sse:?}");
    }
    let v: serde_json::Value = chat(false).await.unwrap().json().await.unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello world");

    // Window closes: the agent unloads the model (its llama child exits), and it comes back when the window opens.
    let running = || {
        std::process::Command::new("pgrep")
            .args(["-f", &dir.to_string_lossy()])
            .output()
            .is_ok_and(|o| o.status.success())
    };
    assert!(running());
    sqlx::query("UPDATE nodes SET mode = 'paused'")
        .execute(&e.pool)
        .await
        .unwrap();
    let t = Instant::now();
    while running() {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "llama must be unloaded when the window closes"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    sqlx::query("UPDATE nodes SET mode = 'forced'")
        .execute(&e.pool)
        .await
        .unwrap();
    let t = Instant::now();
    while !running() {
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "llama must come back when the window opens"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    for _ in 0..40 {
        if chat(false).await.unwrap().status() == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(chat(false).await.unwrap().status(), 200);

    // Node goes away: the socket closes and the route says so.
    drop(agent);
    let t = Instant::now();
    loop {
        let s = chat(false).await.unwrap().status();
        if s == 503 {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "still {s} after the agent died"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------- schedules

#[sqlx::test(migrations = "../../migrations")]
async fn window_closing_drains_the_node_and_gives_the_attempt_back(pool: PgPool) {
    let e = setup(pool, 4, 600, 3).await; // 1 s heartbeat
    let _agent = e.agent_with(
        NODE_CLIENT,
        &e.node_token,
        "echo",
        1,
        &[("HIVER_DRAIN_GRACE_SECS", "1".into())],
    );
    let id = e.job("drain-1", json!({"sleep": 12})).await;
    e.wait_state(id, "RUNNING", Duration::from_secs(30)).await;
    let attempt = |pool: PgPool| async move {
        sqlx::query_scalar::<_, i32>("SELECT attempt FROM jobs WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(attempt(e.pool.clone()).await, 1);

    // Close the node. Heartbeat brings the new state, grace is 1 s, then the job goes back.
    sqlx::query("UPDATE nodes SET mode = 'paused' WHERE id = $1")
        .bind(e.node_id)
        .execute(&e.pool)
        .await
        .unwrap();
    e.wait_state(id, "PENDING", Duration::from_secs(15)).await;
    assert_eq!(
        attempt(e.pool.clone()).await,
        0,
        "a drain must not cost an attempt"
    );
    assert!(
        wait_containers_gone(e.node_id, Duration::from_secs(10)).await,
        "container must be removed"
    );

    // heartbeat shows off_hours, and nothing is claimed while closed (server gate and agent both hold).
    tokio::time::sleep(Duration::from_secs(3)).await;
    let off: bool = sqlx::query_scalar("SELECT off_hours FROM nodes WHERE id = $1")
        .bind(e.node_id)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert!(off, "heartbeat must report off_hours");
    assert_eq!(e.state(id).await, "PENDING");

    // Open again: the job runs to the end.
    sqlx::query("UPDATE nodes SET mode = 'forced' WHERE id = $1")
        .bind(e.node_id)
        .execute(&e.pool)
        .await
        .unwrap();
    e.wait_state(id, "DONE", Duration::from_secs(40)).await;
}

async fn wait_containers_gone(owner: Uuid, within: Duration) -> bool {
    let t = Instant::now();
    while t.elapsed() < within {
        if job_containers(owner).await.is_empty() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    false
}

// ---------------------------------------------------------------- signed updates and OS commands

mod updates {
    use super::*;
    use ed25519_dalek::SigningKey;
    use hiver_agent::{
        commands::Executor,
        os::OsOps,
        updater::{self, Outcome, UpdateError},
    };
    use hiver_core::{
        api::{
            agent::HeartbeatRequest,
            cmd::{CheckResult, InstallResult, Package},
        },
        release,
    };
    use sha2::{Digest, Sha256};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    fn key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }

    /// Insert a release row the way the server would hold it: `signed` is what the signature covers, `stored` is the file.
    async fn put_release(
        e: &Env,
        version: &str,
        signer: &SigningKey,
        signed: &[u8],
        stored: &[u8],
    ) {
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let m = release::sign(signer, signed, version, os, arch).unwrap();
        sqlx::query("INSERT INTO agent_releases (version, os, arch, sha256, signature, file, uploaded_by) VALUES ($1,$2,$3,$4,$5,$6,'test')")
            .bind(version).bind(os).bind(arch)
            .bind(Sha256::digest(stored).to_vec())
            .bind(hex::decode(&m.signature).unwrap())
            .bind(stored)
            .execute(&e.pool).await.unwrap();
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn a_rotated_key_works_only_with_a_chain_from_the_built_in_key(pool: PgPool) {
        let e = setup(pool, 4, 600, 3).await;
        let (c, root) = (client(&e), key(1).verifying_key().to_bytes());
        let exe = exe_in(&e.work.join("rot"));
        let new = vec![6u8; 4096];
        put_release(&e, "0.4.0", &key(2), &new, &new).await; // signed with the NEW key
        let run = || updater::update(&c, &root, "0.1.0", &exe);
        let add = |r: release::Rotation| {
            let pool = e.pool.clone();
            async move {
                sqlx::query("INSERT INTO release_rotations (new_key, signature, uploaded_by) VALUES ($1,$2,'t')")
                    .bind(hex::decode(r.new_key).unwrap()).bind(hex::decode(r.signature).unwrap()).execute(&pool).await.unwrap();
            }
        };
        // No chain: the new key is a stranger.
        assert!(matches!(
            run().await,
            Err(UpdateError::Rejected(release::ReleaseError::BadSignature))
        ));
        // A rotation signed by someone else (a hacked server cannot make one): still refused.
        add(release::sign_rotation(
            &key(9),
            &key(2).verifying_key().to_bytes(),
        ))
        .await;
        assert!(matches!(
            run().await,
            Err(UpdateError::Rejected(release::ReleaseError::BadSignature))
        ));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old binary");
        // The real one, signed by the old key: accepted.
        add(release::sign_rotation(
            &key(1),
            &key(2).verifying_key().to_bytes(),
        ))
        .await;
        assert_eq!(
            run().await.unwrap(),
            Outcome::Replaced {
                version: "0.4.0".into()
            }
        );
    }

    fn client(e: &Env) -> Client {
        Client::new(&e.url(), NODE_CLIENT, NODE_SECRET, &e.node_token).unwrap()
    }

    fn exe_in(dir: &std::path::Path) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("hiver-agent");
        std::fs::write(&p, b"old binary").unwrap();
        p
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn only_a_signed_newer_release_replaces_the_binary(pool: PgPool) {
        let e = setup(pool, 4, 600, 3).await;
        let (c, pk) = (client(&e), key(1).verifying_key().to_bytes());
        let exe = exe_in(&e.work.join("upd"));
        let new = vec![9u8; 4096];
        let run = || updater::update(&c, &pk, "0.1.0", &exe);

        assert!(matches!(run().await, Err(UpdateError::NoRelease)));

        // Signed with another key.
        put_release(&e, "0.2.0", &key(2), &new, &new).await;
        assert!(
            matches!(
                run().await,
                Err(UpdateError::Rejected(release::ReleaseError::BadSignature))
            ),
            "wrong key"
        );
        // Bytes swapped after signing.
        sqlx::query("DELETE FROM agent_releases")
            .execute(&e.pool)
            .await
            .unwrap();
        put_release(&e, "0.2.0", &key(1), &new, b"evil bytes, same version").await;
        assert!(
            matches!(
                run().await,
                Err(UpdateError::Rejected(release::ReleaseError::BadSignature))
            ),
            "tampered file"
        );
        // Downgrade and same version.
        sqlx::query("DELETE FROM agent_releases")
            .execute(&e.pool)
            .await
            .unwrap();
        put_release(&e, "0.0.9", &key(1), &new, &new).await;
        assert!(
            matches!(
                run().await,
                Err(UpdateError::Rejected(
                    release::ReleaseError::NotNewer { .. }
                ))
            ),
            "downgrade"
        );
        sqlx::query("DELETE FROM agent_releases")
            .execute(&e.pool)
            .await
            .unwrap();
        put_release(&e, "0.1.0", &key(1), &new, &new).await;
        assert_eq!(run().await.unwrap(), Outcome::Current);
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            b"old binary",
            "nothing above may touch the binary"
        );
        assert!(
            !exe.with_file_name("hiver-agent.new").exists()
                && !exe.with_file_name("hiver-agent.prev").exists()
        );

        // The good one.
        sqlx::query("DELETE FROM agent_releases")
            .execute(&e.pool)
            .await
            .unwrap();
        put_release(&e, "0.2.0", &key(1), &new, &new).await;
        assert_eq!(
            run().await.unwrap(),
            Outcome::Replaced {
                version: "0.2.0".into()
            }
        );
        assert_eq!(std::fs::read(&exe).unwrap(), new);
        assert_eq!(
            std::fs::read(exe.with_file_name("hiver-agent.prev")).unwrap(),
            b"old binary",
            "kept for rollback"
        );
    }

    #[derive(Default)]
    struct FakeOs {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl OsOps for FakeOs {
        async fn list_updates(&self) -> Result<CheckResult, String> {
            self.calls.lock().unwrap().push("list".into());
            Ok(CheckResult {
                packages: vec![
                    Package {
                        name: "curl".into(),
                        from: "1".into(),
                        to: "2".into(),
                    },
                    Package {
                        name: "openssl".into(),
                        from: "3".into(),
                        to: "4".into(),
                    },
                ],
                reboot_required: false,
            })
        }
        async fn install(&self, p: &[String]) -> Result<InstallResult, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("install {}", p.join(",")));
            Ok(InstallResult {
                installed: p.to_vec(),
                reboot_required: true,
                log_tail: "done".into(),
            })
        }
        async fn reboot(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push("reboot".into());
            Ok(())
        }
    }

    /// Pump heartbeats the way the agent does, handing commands to the executor.
    async fn pump(c: &Client, x: &Arc<Executor>, until: impl Fn() -> bool) {
        let t = Instant::now();
        loop {
            let r = c
                .heartbeat(&HeartbeatRequest {
                    active_jobs: vec![],
                    metrics: None,
                    models: vec![],
                    off_hours: false,
                })
                .await
                .unwrap();
            x.handle(r.commands);
            if until() {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(20), "timed out");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn executor(
        e: &Env,
        os: Arc<FakeOs>,
        pubkey: Option<[u8; 32]>,
        exe: std::path::PathBuf,
        restarted: Arc<AtomicBool>,
    ) -> Arc<Executor> {
        Executor::new(
            client(e),
            os,
            pubkey,
            "0.1.0".into(),
            exe,
            Box::new(|| true),
            Arc::new(AtomicBool::new(false)),
            Box::new(move || restarted.store(true, Ordering::SeqCst)),
        )
    }

    async fn run_state(e: &Env) -> String {
        sqlx::query_scalar("SELECT state FROM os_update_runs")
            .fetch_one(&e.pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn agent_runs_check_install_and_reboot_exactly_as_told(pool: PgPool) {
        let e = setup(pool, 4, 600, 3).await;
        let os = Arc::new(FakeOs::default());
        let x = executor(
            &e,
            os.clone(),
            None,
            exe_in(&e.work.join("o")),
            Arc::new(AtomicBool::new(false)),
        );
        let c = client(&e);

        // An admin started a check.
        let run: Uuid = sqlx::query_scalar("INSERT INTO os_update_runs (node_id, state, started_by) VALUES ($1,'CHECKING','t') RETURNING id").bind(e.node_id).fetch_one(&e.pool).await.unwrap();
        sqlx::query("INSERT INTO node_commands (node_id, run_id, kind, created_by) VALUES ($1,$2,'os_check','t')").bind(e.node_id).bind(run).execute(&e.pool).await.unwrap();
        pump(&c, &x, || !os.calls.lock().unwrap().is_empty()).await;
        let t = Instant::now();
        while run_state(&e).await != "AWAITING_APPROVAL" {
            assert!(t.elapsed() < Duration::from_secs(10));
            pump(&c, &x, || true).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        // Approved: only curl. The node is drained, so the server starts the install.
        sqlx::query(
            "UPDATE os_update_runs SET state = 'DRAINING', approved_packages = '[\"curl\"]'",
        )
        .execute(&e.pool)
        .await
        .unwrap();
        pump(&c, &x, || {
            os.calls
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.starts_with("install"))
        })
        .await;
        assert!(
            os.calls
                .lock()
                .unwrap()
                .contains(&"install curl".to_string()),
            "{:?}",
            os.calls.lock().unwrap()
        );
        let t = Instant::now();
        while run_state(&e).await != "REBOOT_REQUIRED" {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "{}",
                run_state(&e).await
            );
            pump(&c, &x, || true).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        // Reboot: acked first, then the OS call.
        sqlx::query("UPDATE os_update_runs SET state = 'REBOOTING'")
            .execute(&e.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO node_commands (node_id, run_id, kind, created_by) VALUES ($1,$2,'reboot','t')").bind(e.node_id).bind(run).execute(&e.pool).await.unwrap();
        pump(&c, &x, || {
            os.calls.lock().unwrap().contains(&"reboot".to_string())
        })
        .await;
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM node_commands WHERE state IN ('queued','sent')",
        )
        .fetch_one(&e.pool)
        .await
        .unwrap();
        assert_eq!(open, 0, "every command was acked");
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn agent_update_command_installs_then_restarts_and_refuses_without_a_key(pool: PgPool) {
        let e = setup(pool, 4, 600, 3).await;
        let new = vec![5u8; 4096];
        put_release(&e, "0.3.0", &key(1), &new, &new).await;
        let (c, exe) = (client(&e), exe_in(&e.work.join("u")));
        let queue = |e: &Env| {
            let (pool, id) = (e.pool.clone(), e.node_id);
            async move {
                sqlx::query("INSERT INTO node_commands (node_id, kind, created_by) VALUES ($1,'agent_update','t')").bind(id).execute(&pool).await.unwrap()
            }
        };
        let state = |e: &Env| {
            let pool = e.pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT state FROM node_commands ORDER BY created_at DESC LIMIT 1",
                )
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };

        // No key built in: refuses, binary untouched, no restart.
        let restarted = Arc::new(AtomicBool::new(false));
        let x = executor(
            &e,
            Arc::new(FakeOs::default()),
            None,
            exe.clone(),
            restarted.clone(),
        );
        queue(&e).await;
        let t = Instant::now();
        while state(&e).await != "failed" {
            assert!(t.elapsed() < Duration::from_secs(10));
            pump(&c, &x, || true).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(!restarted.load(Ordering::SeqCst));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old binary");

        // With the key: replaced, acked, restart requested.
        let x = executor(
            &e,
            Arc::new(FakeOs::default()),
            Some(key(1).verifying_key().to_bytes()),
            exe.clone(),
            restarted.clone(),
        );
        queue(&e).await;
        let t = Instant::now();
        while !restarted.load(Ordering::SeqCst) {
            assert!(t.elapsed() < Duration::from_secs(10));
            pump(&c, &x, || true).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(std::fs::read(&exe).unwrap(), new);
        assert_eq!(state(&e).await, "acked");
    }
}
