//! OS update runs and signed releases at the HTTP level.

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use hiver_core::keys::{self, KeyKind};
use hiver_server::{
    app,
    queue::{NewJob, create_job},
    testing as t,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN: &str = "admin@example.com";

#[derive(Clone)]
struct Node {
    id: Uuid,
    jwt: String,
    key: String,
}

struct Ctx {
    pool: PgPool,
    router: Router,
    app_id: Uuid,
}

async fn add_node(c: &Ctx, name: &str) -> Node {
    let k = keys::generate(KeyKind::Node);
    let id: Uuid = sqlx::query_scalar("INSERT INTO nodes (name, access_client_id, token_prefix, token_hash) VALUES ($1,$2,$3,$4) RETURNING id")
        .bind(name).bind(format!("{name}.access")).bind(&k.prefix).bind(&k.hash).fetch_one(&c.pool).await.unwrap();
    let n = Node {
        id,
        jwt: t::service_jwt(t::AUD_AGENT, &format!("{name}.access")),
        key: k.display,
    };
    let (s, _) = node_call(c, &n, Method::POST, "/v1/agent/register", json!({"agent_version":"0.1.0","os":"linux","arch":"x86_64","cpu_cores":2,"job_types":["echo"]})).await;
    assert_eq!(s, StatusCode::OK);
    n
}

async fn setup(pool: PgPool) -> Ctx {
    let state = t::state(pool.clone()).await;
    let app_id: Uuid = sqlx::query_scalar("INSERT INTO apps (name, access_client_id, allowed_job_types) VALUES ('app-a','app-a.access','{echo}') RETURNING id").fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO admin_users (email) VALUES ($1)")
        .bind(ADMIN)
        .execute(&pool)
        .await
        .unwrap();
    Ctx {
        router: app::router(state),
        pool,
        app_id,
    }
}

async fn call(
    c: &Ctx,
    m: Method,
    uri: &str,
    headers: &[(&str, String)],
    body: Body,
    json_ct: bool,
) -> (StatusCode, Vec<u8>) {
    let mut b = Request::builder().method(m).uri(uri);
    if json_ct {
        b = b.header("content-type", "application/json");
    }
    for (k, v) in headers {
        b = b.header(*k, v);
    }
    let r = c
        .router
        .clone()
        .oneshot(b.body(body).unwrap())
        .await
        .unwrap();
    let s = r.status();
    (
        s,
        r.into_body().collect().await.unwrap().to_bytes().to_vec(),
    )
}

fn j(b: &[u8]) -> Value {
    serde_json::from_slice(b).unwrap_or(Value::Null)
}

async fn node_call(c: &Ctx, n: &Node, m: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let (s, b) = call(
        c,
        m,
        uri,
        &[
            ("cf-access-jwt-assertion", n.jwt.clone()),
            ("authorization", format!("Bearer {}", n.key)),
        ],
        Body::from(body.to_string()),
        true,
    )
    .await;
    (s, j(&b))
}

async fn admin_as(c: &Ctx, email: &str, m: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let (s, b) = call(
        c,
        m,
        uri,
        &[("cf-access-jwt-assertion", t::user_jwt(t::AUD_ADMIN, email))],
        Body::from(body.to_string()),
        true,
    )
    .await;
    (s, j(&b))
}

async fn admin(c: &Ctx, m: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    admin_as(c, ADMIN, m, uri, body).await
}

async fn heartbeat(c: &Ctx, n: &Node) -> Value {
    let (s, v) = node_call(
        c,
        n,
        Method::POST,
        "/v1/agent/heartbeat",
        json!({"active_jobs":[]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

async fn ack(c: &Ctx, n: &Node, id: &str, state: &str, result: Value) -> StatusCode {
    node_call(
        c,
        n,
        Method::POST,
        &format!("/v1/agent/commands/{id}/ack"),
        json!({"state":state,"result":result}),
    )
    .await
    .0
}

async fn run_state(c: &Ctx, run: &str) -> String {
    sqlx::query_scalar("SELECT state FROM os_update_runs WHERE id = $1::uuid")
        .bind(run)
        .fetch_one(&c.pool)
        .await
        .unwrap()
}

/// Check -> ack packages -> AWAITING_APPROVAL. Returns the run id.
async fn checked(c: &Ctx, n: &Node) -> String {
    let (s, v) = admin(
        c,
        Method::POST,
        &format!("/v1/admin/nodes/{}/os/check", n.id),
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let run = v["run"].as_str().unwrap().to_owned();
    let hb = heartbeat(c, n).await;
    let cmd = &hb["commands"][0];
    assert_eq!(cmd["kind"], "os_check");
    let r = json!({"packages":[{"name":"curl","from":"1","to":"2"},{"name":"openssl","from":"3","to":"4"}],"reboot_required":false});
    assert_eq!(
        ack(c, n, cmd["id"].as_str().unwrap(), "acked", r).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(run_state(c, &run).await, "AWAITING_APPROVAL");
    run
}

fn approve_uri(run: &str) -> String {
    format!("/v1/admin/os-runs/{run}/approve")
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_admins_can_start_or_approve(pool: PgPool) {
    let c = setup(pool).await;
    let n = add_node(&c, "node-1").await;
    let uri = format!("/v1/admin/nodes/{}/os/check", n.id);
    for (who, (s, _)) in [
        (
            "user not in admin_users",
            admin_as(&c, "stranger@example.com", Method::POST, &uri, json!({})).await,
        ),
        (
            "app token",
            call(
                &c,
                Method::POST,
                &uri,
                &[(
                    "cf-access-jwt-assertion",
                    t::service_jwt(t::AUD_API, "app-a.access"),
                )],
                Body::from("{}"),
                true,
            )
            .await
            .pipe(),
        ),
        (
            "node token",
            node_call(&c, &n, Method::POST, &uri, json!({})).await,
        ),
        (
            "nobody",
            call(&c, Method::POST, &uri, &[], Body::from("{}"), true)
                .await
                .pipe(),
        ),
    ] {
        // This server answers every failed login with the same 401 (OWASP API2). It never says "forbidden".
        assert!(
            s == StatusCode::UNAUTHORIZED || s == StatusCode::FORBIDDEN,
            "{who}: {s}"
        );
    }
    let (n_runs,): (i64,) = sqlx::query_as("SELECT count(*) FROM os_update_runs")
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(n_runs, 0);
}

trait Pipe {
    fn pipe(self) -> (StatusCode, Value);
}
impl Pipe for (StatusCode, Vec<u8>) {
    fn pipe(self) -> (StatusCode, Value) {
        (self.0, j(&self.1))
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn full_run_with_drain_install_confirmed_reboot(pool: PgPool) {
    let c = setup(pool).await;
    let n = add_node(&c, "node-1").await;
    let run = checked(&c, &n).await;

    // Approval must be a subset of what the check found, and valid names.
    for bad in [
        json!({"packages":[]}),
        json!({"packages":["curl","bash"]}),
        json!({"packages":["curl; rm -rf /"]}),
        json!({"packages":["curl"],"extra":1}),
    ] {
        assert_eq!(
            admin(&c, Method::POST, &approve_uri(&run), bad.clone())
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}"
        );
    }
    let (s, v) = admin(
        &c,
        Method::POST,
        &approve_uri(&run),
        json!({"packages":["curl"]}),
    )
    .await;
    assert_eq!(
        (s, v["state"].as_str()),
        (StatusCode::OK, Some("DRAINING")),
        "{v}"
    );
    assert_eq!(
        admin(
            &c,
            Method::POST,
            &approve_uri(&run),
            json!({"packages":["curl"]})
        )
        .await
        .0,
        StatusCode::CONFLICT,
        "approve twice"
    );
    let draining: bool = sqlx::query_scalar("SELECT draining FROM nodes WHERE id = $1")
        .bind(n.id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert!(draining);
    let (cs, _) = node_call(
        &c,
        &n,
        Method::POST,
        "/v1/agent/claim",
        json!({"free_slots":1,"job_types":["echo"],"wait_secs":0}),
    )
    .await;
    assert_eq!(cs, StatusCode::NO_CONTENT, "no work while draining");

    // Heartbeat with nothing running: install starts with exactly the approved set.
    let hb = heartbeat(&c, &n).await;
    let cmd = &hb["commands"][0];
    assert_eq!(
        (cmd["kind"].as_str(), cmd["packages"].clone()),
        (Some("os_install"), json!(["curl"]))
    );
    assert_eq!(run_state(&c, &run).await, "INSTALLING");
    // The same command is delivered again until acked.
    assert_eq!(heartbeat(&c, &n).await["commands"][0]["id"], cmd["id"]);
    // Reboot too early.
    let reboot = format!("/v1/admin/os-runs/{run}/reboot");
    assert_eq!(
        admin(&c, Method::POST, &reboot, json!({"confirm":"node-1"}))
            .await
            .0,
        StatusCode::CONFLICT,
        "before REBOOT_REQUIRED"
    );

    let id = cmd["id"].as_str().unwrap();
    assert_eq!(
        ack(
            &c,
            &n,
            id,
            "acked",
            json!({"installed":["curl"],"reboot_required":true,"log_tail":"ok"})
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        ack(&c, &n, id, "acked", json!({})).await,
        StatusCode::NOT_FOUND,
        "second ack is ignored"
    );
    assert_eq!(run_state(&c, &run).await, "REBOOT_REQUIRED");

    // Reboot needs the typed node name.
    for bad in [
        json!({"confirm":""}),
        json!({"confirm":"node-2"}),
        json!({"confirm":"NODE-1"}),
        json!({}),
    ] {
        let (s, _) = admin(&c, Method::POST, &reboot, bad.clone()).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    assert_eq!(run_state(&c, &run).await, "REBOOT_REQUIRED");
    // ...and an empty node.
    sqlx::query("UPDATE jobs SET state = state")
        .execute(&c.pool)
        .await
        .unwrap();
    queue_running_job(&c, &n).await;
    assert_eq!(
        admin(&c, Method::POST, &reboot, json!({"confirm":"node-1"}))
            .await
            .0,
        StatusCode::CONFLICT,
        "jobs still running"
    );
    sqlx::query("UPDATE jobs SET state = 'DONE', lease_token = NULL, lease_expires_at = NULL, finished_at = now()").execute(&c.pool).await.unwrap();

    let (s, v) = admin(&c, Method::POST, &reboot, json!({"confirm":"node-1"})).await;
    assert_eq!(
        (s, v["state"].as_str()),
        (StatusCode::OK, Some("REBOOTING")),
        "{v}"
    );
    let hb = heartbeat(&c, &n).await;
    assert_eq!(hb["commands"][0]["kind"], "reboot");
    ack(
        &c,
        &n,
        hb["commands"][0]["id"].as_str().unwrap(),
        "acked",
        json!({}),
    )
    .await;
    assert_eq!(run_state(&c, &run).await, "REBOOTING");

    // The agent comes back after the reboot.
    let (s, _) = node_call(&c, &n, Method::POST, "/v1/agent/register", json!({"agent_version":"0.1.0","os":"linux","arch":"x86_64","cpu_cores":2,"job_types":["echo"]})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(run_state(&c, &run).await, "DONE");
    let draining: bool = sqlx::query_scalar("SELECT draining FROM nodes WHERE id = $1")
        .bind(n.id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert!(!draining, "node works again");
    let (audits,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM audit_log WHERE action LIKE 'os.%'")
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert!(audits >= 5, "each step is audited ({audits})");
}

async fn queue_running_job(c: &Ctx, n: &Node) {
    create_job(
        &c.pool,
        NewJob {
            app_id: c.app_id,
            job_type: "echo".into(),
            params: json!({}),
            idempotency_key: Uuid::new_v4().to_string(),
            request_hash: vec![1],
            priority: 5,
            inputs: vec![],
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE jobs SET state='RUNNING', attempt=1, node_id=$1, lease_token=gen_random_uuid(), lease_expires_at=now()+interval '1 hour', started_at=now() WHERE state='PENDING'").bind(n.id).execute(&c.pool).await.unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn install_waits_for_running_jobs_even_if_the_agent_says_it_is_idle(pool: PgPool) {
    let c = setup(pool).await;
    let n = add_node(&c, "node-1").await;
    let run = checked(&c, &n).await;
    queue_running_job(&c, &n).await;
    admin(
        &c,
        Method::POST,
        &approve_uri(&run),
        json!({"packages":["curl"]}),
    )
    .await;
    assert_eq!(
        heartbeat(&c, &n).await["commands"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(run_state(&c, &run).await, "DRAINING");
    sqlx::query("UPDATE jobs SET state = 'DONE', lease_token = NULL, lease_expires_at = NULL, finished_at = now()").execute(&c.pool).await.unwrap();
    assert_eq!(heartbeat(&c, &n).await["commands"][0]["kind"], "os_install");
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_second_update_cannot_run_at_the_same_time(pool: PgPool) {
    let c = setup(pool).await;
    let (a, b) = (add_node(&c, "node-1").await, add_node(&c, "node-2").await);
    let (ra, rb) = (checked(&c, &a).await, checked(&c, &b).await); // checking is read-only: both fine
    assert_eq!(
        admin(
            &c,
            Method::POST,
            &approve_uri(&ra),
            json!({"packages":["curl"]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let (s, v) = admin(
        &c,
        Method::POST,
        &approve_uri(&rb),
        json!({"packages":["curl"]}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        run_state(&c, &rb).await,
        "AWAITING_APPROVAL",
        "the refused run is untouched"
    );
    // A node cannot have two open runs either.
    assert_eq!(
        admin(
            &c,
            Method::POST,
            &format!("/v1/admin/nodes/{}/os/check", b.id),
            json!({})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    // Cancel frees the slot and the node.
    assert_eq!(
        admin(
            &c,
            Method::POST,
            &format!("/v1/admin/os-runs/{ra}/cancel"),
            json!({})
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let draining: bool = sqlx::query_scalar("SELECT draining FROM nodes WHERE id = $1")
        .bind(a.id)
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert!(!draining);
    assert_eq!(
        admin(
            &c,
            Method::POST,
            &approve_uri(&rb),
            json!({"packages":["curl"]})
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_install_ends_the_run_and_frees_the_node(pool: PgPool) {
    let c = setup(pool).await;
    let n = add_node(&c, "node-1").await;
    let run = checked(&c, &n).await;
    admin(
        &c,
        Method::POST,
        &approve_uri(&run),
        json!({"packages":["curl"]}),
    )
    .await;
    let hb = heartbeat(&c, &n).await;
    ack(
        &c,
        &n,
        hb["commands"][0]["id"].as_str().unwrap(),
        "failed",
        json!({"log_tail":"E: dpkg was interrupted"}),
    )
    .await;
    assert_eq!(run_state(&c, &run).await, "FAILED");
    let (log, draining): (Option<String>, bool) = sqlx::query_as(
        "SELECT r.log_tail, n.draining FROM os_update_runs r JOIN nodes n ON n.id = r.node_id",
    )
    .fetch_one(&c.pool)
    .await
    .unwrap();
    assert_eq!(
        (log.as_deref(), draining),
        (Some("E: dpkg was interrupted"), false)
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_node_cannot_ack_another_nodes_command(pool: PgPool) {
    let c = setup(pool).await;
    let (a, b) = (add_node(&c, "node-1").await, add_node(&c, "node-2").await);
    admin(
        &c,
        Method::POST,
        &format!("/v1/admin/nodes/{}/os/check", a.id),
        json!({}),
    )
    .await;
    let id = heartbeat(&c, &a).await["commands"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        ack(&c, &b, &id, "acked", json!({"packages":[{"name":"curl"}]})).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        heartbeat(&c, &b).await["commands"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "commands are per node"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn releases_are_stored_newest_wins_and_nodes_only_download(pool: PgPool) {
    let c = setup(pool).await;
    let n = add_node(&c, "node-1").await;
    let sig = "ab".repeat(64);
    let up = |ver: &str, sig: &str, bytes: Vec<u8>| {
        let uri = format!("/v1/admin/releases?version={ver}&os=linux&arch=x86_64&signature={sig}");
        let c = &c;
        async move {
            call(
                c,
                Method::POST,
                &uri,
                &[("cf-access-jwt-assertion", t::user_jwt(t::AUD_ADMIN, ADMIN))],
                Body::from(bytes),
                false,
            )
            .await
            .0
        }
    };
    let bin = vec![7u8; 4096];
    assert_eq!(up("0.9.0", &sig, bin.clone()).await, StatusCode::CREATED);
    assert_eq!(
        up("0.10.0", &sig, vec![8u8; 4096]).await,
        StatusCode::CREATED
    );
    assert_eq!(
        up("0.10.0", &sig, bin.clone()).await,
        StatusCode::CONFLICT,
        "versions are immutable"
    );
    assert_eq!(
        up("0.11.0", "zz", bin.clone()).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "bad signature text"
    );
    assert_eq!(
        up("v1", &sig, bin.clone()).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "bad version"
    );
    assert_eq!(
        up("0.12.0", &sig, vec![1u8; 10]).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "too small"
    );

    let (s, v) = node_call(
        &c,
        &n,
        Method::GET,
        "/v1/agent/release/latest?os=linux&arch=x86_64",
        json!(null),
    )
    .await;
    assert_eq!(
        (s, v["manifest"]["version"].as_str()),
        (StatusCode::OK, Some("0.10.0")),
        "numeric order"
    );
    let dl = v["download"].as_str().unwrap();
    let (s, body) = call(
        &c,
        Method::GET,
        dl,
        &[
            ("cf-access-jwt-assertion", n.jwt.clone()),
            ("authorization", format!("Bearer {}", n.key)),
        ],
        Body::empty(),
        false,
    )
    .await;
    assert_eq!((s, body), (StatusCode::OK, vec![8u8; 4096]));
    assert_eq!(
        node_call(
            &c,
            &n,
            Method::GET,
            "/v1/agent/release/latest?os=windows&arch=x86_64",
            json!(null)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    // An app cannot download agents.
    let (s, _) = call(
        &c,
        Method::GET,
        dl,
        &[(
            "cf-access-jwt-assertion",
            t::service_jwt(t::AUD_API, "app-a.access"),
        )],
        Body::empty(),
        false,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = "../../migrations")]
async fn rotations_are_admin_only_validated_and_offered_to_nodes(pool: PgPool) {
    let c = setup(pool).await;
    let n = add_node(&c, "node-1").await;
    let (key, sig) = ("11".repeat(32), "22".repeat(64));
    let body = json!({"new_key": key, "signature": sig});
    let uri = "/v1/admin/releases/rotation";
    assert_eq!(
        admin(&c, Method::POST, uri, body.clone()).await.0,
        StatusCode::CREATED
    );
    assert_eq!(
        admin(&c, Method::POST, uri, body.clone()).await.0,
        StatusCode::CONFLICT,
        "same entry twice"
    );
    assert_eq!(
        admin(
            &c,
            Method::POST,
            uri,
            json!({"new_key": key, "signature": "55".repeat(64)})
        )
        .await
        .0,
        StatusCode::CREATED,
        "a bogus entry for a key cannot block the real one"
    );
    for bad in [
        json!({"new_key":"zz","signature":sig}),
        json!({"new_key":key,"signature":"00"}),
        json!({"new_key":"33".repeat(32),"signature":sig,"x":1}),
    ] {
        assert_eq!(
            admin(&c, Method::POST, uri, bad.clone()).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}"
        );
    }
    assert_eq!(
        admin_as(
            &c,
            "stranger@example.com",
            Method::POST,
            uri,
            json!({"new_key":"44".repeat(32),"signature":sig})
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        node_call(&c, &n, Method::POST, uri, body).await.0,
        StatusCode::UNAUTHORIZED,
        "nodes cannot publish rotations"
    );
    sqlx::query("INSERT INTO agent_releases (version, os, arch, sha256, signature, file, uploaded_by) VALUES ('0.2.0','linux','x86_64',$1,$2,'\\x00','t')").bind(vec![0u8; 32]).bind(vec![0u8; 64]).execute(&c.pool).await.unwrap();
    let (s, v) = node_call(
        &c,
        &n,
        Method::GET,
        "/v1/agent/release/latest?os=linux&arch=x86_64",
        json!(null),
    )
    .await;
    assert_eq!(
        (s, v["rotations"][0]["new_key"].as_str()),
        (StatusCode::OK, Some(key.as_str()))
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn os_runs_start_on_linux_and_windows_nodes_only(pool: PgPool) {
    let c = setup(pool).await;
    let n = add_node(&c, "node-1").await;
    for (os, want) in [
        ("windows", StatusCode::ACCEPTED),
        ("macos", StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        sqlx::query("UPDATE nodes SET os = $1")
            .bind(os)
            .execute(&c.pool)
            .await
            .unwrap();
        let (s, v) = admin(
            &c,
            Method::POST,
            &format!("/v1/admin/nodes/{}/os/check", n.id),
            json!({}),
        )
        .await;
        assert_eq!(s, want, "{os}: {v}");
        sqlx::query("UPDATE os_update_runs SET state='FAILED'")
            .execute(&c.pool)
            .await
            .unwrap();
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_squatting_release_can_be_deleted_so_the_real_one_goes_up(pool: PgPool) {
    let c = setup(pool).await;
    let n = add_node(&c, "node-1").await;
    let up = |ver: &str, byte: u8| {
        let uri = format!(
            "/v1/admin/releases?version={ver}&os=linux&arch=x86_64&signature={}",
            "ab".repeat(64)
        );
        let c = &c;
        async move {
            call(
                c,
                Method::POST,
                &uri,
                &[("cf-access-jwt-assertion", t::user_jwt(t::AUD_ADMIN, ADMIN))],
                Body::from(vec![byte; 2048]),
                false,
            )
            .await
            .0
        }
    };
    assert_eq!(
        up("9.9.9", 1).await,
        StatusCode::CREATED,
        "bogus, highest version"
    );
    assert_eq!(up("1.0.0", 2).await, StatusCode::CREATED);
    assert_eq!(latest(&c, &n).await.as_deref(), Some("9.9.9"));
    let del = "/v1/admin/releases/9.9.9?os=linux&arch=x86_64";
    assert_eq!(
        admin_as(&c, "stranger@example.com", Method::DELETE, del, json!(null))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        node_call(&c, &n, Method::DELETE, del, json!(null)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        admin(
            &c,
            Method::DELETE,
            "/v1/admin/releases/9.9.9?os=linux",
            json!(null)
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        admin(&c, Method::DELETE, del, json!(null)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        admin(&c, Method::DELETE, del, json!(null)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(latest(&c, &n).await.as_deref(), Some("1.0.0"));
    assert_eq!(
        up("9.9.9", 3).await,
        StatusCode::CREATED,
        "the real 9.9.9 can go up now"
    );
    let (n,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM audit_log WHERE action = 'release.delete'")
            .fetch_one(&c.pool)
            .await
            .unwrap();
    assert_eq!(n, 1);
}

async fn latest(c: &Ctx, n: &Node) -> Option<String> {
    let (_, v) = node_call(
        c,
        n,
        Method::GET,
        "/v1/agent/release/latest?os=linux&arch=x86_64",
        json!(null),
    )
    .await;
    v["manifest"]["version"].as_str().map(str::to_owned)
}
