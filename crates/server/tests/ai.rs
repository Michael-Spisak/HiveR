//! AI: catalog, fit, placements, and sync chat through a fake agent socket (real TCP, real router).

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use futures_util::{SinkExt, StreamExt};
use hiver_core::keys::{self, KeyKind};
use hiver_server::{app, testing as t};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN: &str = "admin@example.com";

struct Ctx {
    pool: PgPool,
    router: Router,
    base: String,
    app_jwt: String,
    app_key: String,
    node_jwt: String,
    node_key: String,
    node_id: Uuid,
}

async fn setup(pool: PgPool) -> Ctx {
    let state = t::state(pool.clone()).await;
    let router = app::router(state);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("127.0.0.1:{}", l.local_addr().unwrap().port());
    let r2 = router.clone();
    tokio::spawn(async move { axum::serve(l, r2).await.unwrap() });

    let ak = keys::generate(KeyKind::App);
    let app_id: Uuid = sqlx::query_scalar("INSERT INTO apps (name, access_client_id, allowed_job_types, ai_enabled) VALUES ('app-a','app-a.access','{echo}', true) RETURNING id").fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO app_keys (app_id, prefix, key_hash) VALUES ($1,$2,$3)")
        .bind(app_id)
        .bind(&ak.prefix)
        .bind(&ak.hash)
        .execute(&pool)
        .await
        .unwrap();
    let nk = keys::generate(KeyKind::Node);
    let node_id: Uuid = sqlx::query_scalar("INSERT INTO nodes (name, access_client_id, token_prefix, token_hash, ram_free_mb, disk_free_mb) VALUES ('node-1','node-1.access',$1,$2, 9000, 80000) RETURNING id").bind(&nk.prefix).bind(&nk.hash).fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO admin_users (email) VALUES ($1)")
        .bind(ADMIN)
        .execute(&pool)
        .await
        .unwrap();
    Ctx {
        pool,
        router,
        base,
        app_jwt: t::service_jwt(t::AUD_API, "app-a.access"),
        app_key: ak.display,
        node_jwt: t::service_jwt(t::AUD_AGENT, "node-1.access"),
        node_key: nk.display,
        node_id,
    }
}

async fn admin(c: &Ctx, m: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(m)
        .uri(uri)
        .header("cf-access-jwt-assertion", t::user_jwt(t::AUD_ADMIN, ADMIN))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let r = c.router.clone().oneshot(req).await.unwrap();
    let s = r.status();
    let b = r.into_body().collect().await.unwrap().to_bytes();
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn model_body(name: &str, kind: &str) -> Value {
    json!({"name":name,"kind":kind,"file_url":"https://huggingface.co/x/y/resolve/main/m.gguf","sha256":"ab".repeat(32),
           "size_bytes": 1100u64 * 1024 * 1024, "n_layers": 28, "kv_bytes_per_token": 114688, "license":"apache-2.0"})
}

async fn add_model(c: &Ctx, name: &str, kind: &str) -> Uuid {
    let (s, v) = admin(c, Method::POST, "/v1/admin/models", model_body(name, kind)).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    v["id"].as_str().unwrap().parse().unwrap()
}

async fn place(c: &Ctx, model: Uuid) -> (StatusCode, Value) {
    admin(
        c,
        Method::POST,
        "/v1/admin/placements",
        json!({"model_id": model, "node_id": c.node_id}),
    )
    .await
}

/// Fake agent: connects the socket and reports `loaded`.
async fn agent_socket(
    c: &Ctx,
    loaded: &[&str],
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let mut req = format!("ws://{}/v1/agent/ws", c.base)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("cf-access-jwt-assertion", c.node_jwt.parse().unwrap());
    req.headers_mut().insert(
        "authorization",
        format!("Bearer {}", c.node_key).parse().unwrap(),
    );
    let (mut ws, _) = connect_async(req).await.unwrap();
    ws.send(Message::text(
        json!({"type":"models","loaded":loaded}).to_string(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    ws
}

type Sock =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Next JSON text frame, skipping pings.
async fn next_json(ws: &mut Sock) -> Value {
    loop {
        let m = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timeout")
            .expect("closed")
            .expect("ws error");
        if let Message::Text(t) = m {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

fn http() -> reqwest::Client {
    reqwest::Client::new()
}

fn chat(c: &Ctx, body: Value) -> reqwest::RequestBuilder {
    http()
        .post(format!("http://{}/v1/ai/chat/completions", c.base))
        .header("cf-access-jwt-assertion", &c.app_jwt)
        .bearer_auth(&c.app_key)
        .json(&body)
}

fn msg(model: &str, stream: bool) -> Value {
    json!({"model":model,"messages":[{"role":"user","content":"hi"}],"stream":stream})
}

#[sqlx::test(migrations = "../../migrations")]
async fn fit_matches_hand_computed_numbers(pool: PgPool) {
    let c = setup(pool).await;
    let m = add_model(&c, "qwen-test", "chat").await;
    // 1100 + KV 448 + 512 + 1024 = 3084 needed; 9000 free -> fits.
    let (s, v) = admin(
        &c,
        Method::GET,
        &format!("/v1/admin/models/{m}/fit?node_id={}", c.node_id),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (
            v["fit"]["verdict"].as_str(),
            v["fit"]["ram_needed_mb"].as_i64(),
            v["label"].as_str()
        ),
        (Some("fits"), Some(3084), Some("estimate"))
    );
    // Running job with a 6000 MiB limit eats the room: 9000 - 6000 = 3000 < 3084 -> no, missing 84.
    sqlx::query("UPDATE job_types SET mem_mb = 6000 WHERE name = 'echo'")
        .execute(&c.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET ram_free_mb = 9000 WHERE id = $1")
        .bind(c.node_id)
        .execute(&c.pool)
        .await
        .unwrap();
    let (s, _) = place(&c, m).await;
    assert_eq!(s, StatusCode::CREATED);
    sqlx::query("DELETE FROM model_placements")
        .execute(&c.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET ram_free_mb = 3000 WHERE id = $1")
        .bind(c.node_id)
        .execute(&c.pool)
        .await
        .unwrap();
    let (s, v) = place(&c, m).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("does_not_fit")),
        "{v}"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn catalog_rejects_bad_models(pool: PgPool) {
    let c = setup(pool).await;
    for (field, val) in [
        ("file_url", json!("http://huggingface.co/m.gguf")),
        ("file_url", json!("https://127.0.0.1/m.gguf")),
        ("sha256", json!("abcd")),
        ("kind", json!("image")),
        ("name", json!("Bad Name")),
    ] {
        let mut b = model_body("ok-name", "chat");
        b[field] = val.clone();
        let (s, _) = admin(&c, Method::POST, "/v1/admin/models", b).await;
        assert!(s.is_client_error(), "{field}={val} gave {s}");
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn heartbeat_hands_out_placements_and_records_state(pool: PgPool) {
    let c = setup(pool).await;
    let m = add_model(&c, "qwen-test", "chat").await;
    assert_eq!(place(&c, m).await.0, StatusCode::CREATED);
    let hb = |body: Value| {
        http()
            .post(format!("http://{}/v1/agent/heartbeat", c.base))
            .header("cf-access-jwt-assertion", &c.node_jwt)
            .bearer_auth(&c.node_key)
            .json(&body)
            .send()
    };
    let v: Value =
        hb(json!({"active_jobs":[],"models":[{"name":"qwen-test","state":"downloading"}]}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(v["placements"][0]["name"], "qwen-test");
    assert_eq!(v["placements"][0]["sha256"], "ab".repeat(32));
    let (state,): (String,) = sqlx::query_as("SELECT actual_state FROM model_placements")
        .fetch_one(&c.pool)
        .await
        .unwrap();
    assert_eq!(state, "downloading");
    let bad = hb(json!({"active_jobs":[],"models":[{"name":"qwen-test","state":"hacked"}]}))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
    // Disabling the model removes it from the node's list.
    admin(
        &c,
        Method::PATCH,
        &format!("/v1/admin/models/{m}"),
        json!({"enabled": false}),
    )
    .await;
    let v: Value = hb(json!({"active_jobs":[]}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["placements"].as_array().unwrap().len(), 0);
}

#[sqlx::test(migrations = "../../migrations")]
async fn chat_streams_through_the_node_socket(pool: PgPool) {
    let c = setup(pool).await;
    let m = add_model(&c, "qwen-test", "chat").await;
    place(&c, m).await;
    let mut ws = agent_socket(&c, &["qwen-test"]).await;

    let req = tokio::spawn(chat(&c, msg("qwen-test", true)).send());
    let f = next_json(&mut ws).await;
    assert_eq!(
        (
            f["type"].as_str(),
            f["path"].as_str(),
            f["stream"].as_bool()
        ),
        (Some("ai.request"), Some("/v1/chat/completions"), Some(true))
    );
    assert_eq!(f["body"]["messages"][0]["content"], "hi");
    let id = f["req_id"].as_str().unwrap();
    for d in ["{\"t\":\"Hel\"}", "{\"t\":\"lo\"}"] {
        ws.send(Message::text(
            json!({"type":"ai.chunk","req_id":id,"data":d}).to_string(),
        ))
        .await
        .unwrap();
    }
    ws.send(Message::text(
        json!({"type":"ai.end","req_id":id}).to_string(),
    ))
    .await
    .unwrap();

    let resp = req.await.unwrap().unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    let body = resp.text().await.unwrap();
    assert_eq!(
        body,
        "data: {\"t\":\"Hel\"}\n\ndata: {\"t\":\"lo\"}\n\ndata: [DONE]\n\n"
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn non_stream_chat_and_embeddings(pool: PgPool) {
    let c = setup(pool).await;
    let (cm, em) = (
        add_model(&c, "chat-m", "chat").await,
        add_model(&c, "embed-m", "embed").await,
    );
    place(&c, cm).await;
    place(&c, em).await;
    let mut ws = agent_socket(&c, &["chat-m", "embed-m"]).await;
    let req = tokio::spawn(
        http()
            .post(format!("http://{}/v1/ai/embeddings", c.base))
            .header("cf-access-jwt-assertion", &c.app_jwt)
            .bearer_auth(&c.app_key)
            .json(&json!({"model":"embed-m","input":["a","b"]}))
            .send(),
    );
    let f = next_json(&mut ws).await;
    assert_eq!(f["path"], "/v1/embeddings");
    let id = f["req_id"].as_str().unwrap();
    ws.send(Message::text(
        json!({"type":"ai.chunk","req_id":id,"data":"{\"data\":[1,2]}"}).to_string(),
    ))
    .await
    .unwrap();
    ws.send(Message::text(
        json!({"type":"ai.end","req_id":id}).to_string(),
    ))
    .await
    .unwrap();
    let v: Value = req.await.unwrap().unwrap().json().await.unwrap();
    assert_eq!(v["data"], json!([1, 2]));
    // Wrong kind for the route.
    let r = http()
        .post(format!("http://{}/v1/ai/embeddings", c.base))
        .header("cf-access-jwt-assertion", &c.app_jwt)
        .bearer_auth(&c.app_key)
        .json(&json!({"model":"chat-m","input":["a"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 422);
}

#[sqlx::test(migrations = "../../migrations")]
async fn no_node_gives_503_with_retry_after(pool: PgPool) {
    let c = setup(pool).await;
    let m = add_model(&c, "qwen-test", "chat").await;
    place(&c, m).await;
    let r = chat(&c, msg("qwen-test", true)).send().await.unwrap();
    assert_eq!(r.status(), 503);
    assert!(r.headers().contains_key("retry-after"));
    assert_eq!(
        r.json::<Value>().await.unwrap()["code"],
        "no_node_for_model"
    );
    // Socket up, model not loaded: same answer.
    let _ws = agent_socket(&c, &[]).await;
    assert_eq!(
        chat(&c, msg("qwen-test", false))
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn node_cannot_claim_a_model_it_was_not_given(pool: PgPool) {
    let c = setup(pool).await;
    add_model(&c, "qwen-test", "chat").await; // no placement
    let _ws = agent_socket(&c, &["qwen-test"]).await;
    assert_eq!(
        chat(&c, msg("qwen-test", false))
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn app_rules(pool: PgPool) {
    let c = setup(pool).await;
    let m = add_model(&c, "qwen-test", "chat").await;
    place(&c, m).await;
    let _ws = agent_socket(&c, &["qwen-test"]).await;
    let mut b = msg("qwen-test", false);
    b["logit_bias"] = json!({});
    assert_eq!(
        chat(&c, b).send().await.unwrap().status(),
        422,
        "unknown field"
    );
    let mut b = msg("qwen-test", false);
    b["max_tokens"] = json!(100000);
    assert_eq!(
        chat(&c, b).send().await.unwrap().status(),
        422,
        "max_tokens cap"
    );
    assert_eq!(
        chat(&c, msg("nope", false)).send().await.unwrap().status(),
        422,
        "unknown model"
    );
    let big =
        json!({"model":"qwen-test","messages":[{"role":"user","content":"x".repeat(300_000)}]});
    assert_eq!(
        chat(&c, big).send().await.unwrap().status(),
        413,
        "body cap"
    );
    // No credentials, node credentials on the app route.
    let r = http()
        .post(format!("http://{}/v1/ai/chat/completions", c.base))
        .json(&msg("qwen-test", false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let r = http()
        .post(format!("http://{}/v1/ai/chat/completions", c.base))
        .header("cf-access-jwt-assertion", &c.node_jwt)
        .bearer_auth(&c.node_key)
        .json(&msg("qwen-test", false))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    // AI switched off for the app.
    sqlx::query("UPDATE apps SET ai_enabled = false")
        .execute(&c.pool)
        .await
        .unwrap();
    assert_eq!(
        chat(&c, msg("qwen-test", false))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn revoking_the_node_closes_its_socket_and_fails_requests(pool: PgPool) {
    let c = setup(pool).await;
    let m = add_model(&c, "qwen-test", "chat").await;
    place(&c, m).await;
    let mut ws = agent_socket(&c, &["qwen-test"]).await;
    let req = tokio::spawn(chat(&c, msg("qwen-test", false)).send());
    next_json(&mut ws).await; // request arrived
    let (s, _) = admin(
        &c,
        Method::DELETE,
        &format!("/v1/admin/nodes/{}", c.node_id),
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(req.await.unwrap().unwrap().status(), 502);
    let end = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(Ok(m)) = ws.next().await {
            if matches!(m, Message::Close(_)) {
                return true;
            }
        }
        true
    })
    .await;
    assert!(end.is_ok(), "socket must close");
    assert_eq!(
        chat(&c, msg("qwen-test", false))
            .send()
            .await
            .unwrap()
            .status(),
        503
    );
}

#[sqlx::test(migrations = "../../migrations")]
async fn bad_frame_closes_the_socket(pool: PgPool) {
    let c = setup(pool).await;
    let mut ws = agent_socket(&c, &[]).await;
    ws.send(Message::text("{\"type\":\"evil\"}")).await.unwrap();
    let r = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                _ => {}
            }
        }
    })
    .await;
    assert!(r.is_ok());
}

#[sqlx::test(migrations = "../../migrations")]
async fn closed_node_gets_no_ai_requests(pool: PgPool) {
    let c = setup(pool).await;
    let m = add_model(&c, "qwen-test", "chat").await;
    place(&c, m).await;
    let _ws = agent_socket(&c, &["qwen-test"]).await;
    sqlx::query("UPDATE nodes SET mode = 'paused'")
        .execute(&c.pool)
        .await
        .unwrap();
    assert_eq!(
        chat(&c, msg("qwen-test", false))
            .send()
            .await
            .unwrap()
            .status(),
        503,
        "paused"
    );
    sqlx::query("UPDATE nodes SET mode = 'auto', draining = true")
        .execute(&c.pool)
        .await
        .unwrap();
    assert_eq!(
        chat(&c, msg("qwen-test", false))
            .send()
            .await
            .unwrap()
            .status(),
        503,
        "draining"
    );
}
