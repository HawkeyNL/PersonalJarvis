//! Copier setup over HTTP with a fake signal ingest: who may call it, what an
//! approval has to be, and that an approval is checked again on every load.

use super::*;
use jarvis_api::copier::config::{ApprovalError, ApprovedConfig, ExitConfig};
use jarvis_api::copier::{ingest::IngestClient, store, Copier};
use jarvis_client_core::copier::{ConfigOperation, CopierConfigApproval};
use time::OffsetDateTime;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

const BASE: &str = "/v1/trading/copier";
const SECRET_TEXT: &str = "buy gold sl 2400 tp 2500";

const ROUTES: [(&str, &str); 9] = [
    ("GET", "/guilds"),
    ("GET", "/guilds/1/channels"),
    ("GET", "/channels"),
    ("GET", "/channels/11"),
    ("GET", "/channels/11/history?days=7"),
    ("POST", "/channels/11/preview"),
    ("POST", "/channels/11/versions"),
    ("POST", "/channels/11/approve"),
    ("DELETE", "/channels/11"),
];

fn fake_ingest(dir: &std::path::Path) -> Copier {
    let socket = dir.join("ingest.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                let _ = BufReader::new(read).read_line(&mut line).await;
                let request: Value = serde_json::from_str(&line).unwrap_or_default();
                let message = |id: &str, content: &str| {
                    json!({"message": {
                        "message_id": id, "channel_id": "11", "guild_id": "1", "author_id": "31",
                        "content": content, "content_truncated": false, "reply_to": null,
                        "forwarded": false, "created_at_ms": 1_700_000_000_000_i64,
                        "edited_at_ms": null, "has_attachments": false,
                    }})
                };
                let lines = match request["kind"].as_str() {
                    Some("list_guilds") => vec![json!({"ok": [{"id": "1", "name": "Server"}]})],
                    Some("list_channels") if request["guild_id"] == "1" => vec![json!({"ok": [
                        {"id": "11", "name": "signals", "parent_id": null, "position": 0},
                    ]})],
                    Some("history") if request["channel_id"] == "11" => vec![
                        message("22", "sl to entry"),
                        message("21", SECRET_TEXT),
                        json!({"end": {"count": 2, "complete": true, "undecodable": 0}}),
                    ],
                    _ => vec![json!({"error": {"code": "not_found"}})],
                };
                for line in lines {
                    let _ = write.write_all(format!("{line}\n").as_bytes()).await;
                }
            });
        }
    });
    // SAFETY: geteuid has no preconditions.
    Copier::new(IngestClient::new(socket, unsafe { libc::geteuid() }))
}

fn config(symbol: &str) -> Value {
    json!({
        "template": {
            "version": 1,
            "authors": ["31"],
            "instruments": {"XAUUSD": ["gold"]},
            "entry_patterns": [
                "(?P<side>buy|sell) (?P<instrument>gold) sl (?P<sl>[0-9.]+) tp (?P<tp1>[0-9.]+)"
            ],
            "side_words": {"buy": ["buy"], "sell": ["sell"]},
            "followups": [{"actions": ["move_sl_to_entry"], "pattern": "sl to entry"}],
            "decimal_separator": "."
        },
        "symbols": {"simulation": {"XAUUSD": symbol}, "production": {}}
    })
}

async fn call(
    app: &axum::Router,
    token: &str,
    (method, path): (&str, &str),
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!("{BASE}{path}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[tokio::test]
async fn copier_routes_refuse_missing_or_invalid_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = state(jarvis_store::Database::init(), None).await;
    state.copier = Some(Arc::new(fake_ingest(dir.path())));
    let app = build_router(state);
    for route in ROUTES {
        // A valid body, so the refusal is about the session.
        let body = json!({"days": 7, "guild_id": "1", "config": config("XAUTUSDT")});
        let (status, _) = call(&app, "not-a-session", route, Some(body)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{route:?}");
    }
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn copier_config_takes_a_signature_to_activate_and_keep_active(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("copier_api_{}", Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let off = state(db.clone(), None).await;
    let dir = tempfile::tempdir()?;
    let mut on = off.clone();
    on.copier = Some(Arc::new(fake_ingest(dir.path())));
    let (off, app) = (build_router(off), build_router(on));
    let signing = SigningKey::from_bytes(&rand::random());
    let (token, _) = enroll_login(&app, &signing).await;
    let (other_token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;

    // Off: nothing answers, whatever the request.
    for route in ROUTES.into_iter().filter(|(method, _)| *method != "POST") {
        let (status, _) = call(&off, &token, route, None).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{route:?}");
    }

    let get = |path: &'static str| call(&app, &token, ("GET", path), None);
    let post = |path: &'static str, body: Value| call(&app, &token, ("POST", path), Some(body));
    assert_eq!(
        get("/guilds").await.1,
        json!({"guilds": [{"id": "1", "name": "Server"}]})
    );
    assert_eq!(
        get("/guilds/1/channels").await.1,
        json!({"channels": [{"id": "11", "name": "signals"}]})
    );
    assert_eq!(get("/guilds/x/channels").await.0, StatusCode::BAD_REQUEST);
    let (status, refused) = get("/guilds/2/channels").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused["error"].is_string());
    assert_eq!(get("/channels").await.1, json!({"channels": []}));
    assert_eq!(get("/channels/11").await.0, StatusCode::NOT_FOUND);

    let (status, history) = get("/channels/11/history?days=7").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(history["complete"], true);
    assert_eq!(history["messages"][1]["content"], SECRET_TEXT);
    assert_eq!(
        get("/channels/11/history?days=8").await.0,
        StatusCode::BAD_REQUEST
    );
    let preview = json!({"days": 7, "config": config("XAUTUSDT")});
    let (status, preview) = post("/channels/11/preview", preview).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["messages"][0]["target_message_id"], "21");
    assert_eq!(
        preview["messages"][1]["outcome"]["entry"]["instrument"],
        "XAUUSD"
    );

    // Drafts: refused with a reason, for a channel Discord does not list in
    // that server, or saved without becoming active.
    let mut bad = config("XAUTUSDT");
    bad["template"]["entry_patterns"][0] = json!("(");
    let (status, refused) = post(
        "/channels/11/versions",
        json!({"guild_id": "1", "config": bad}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(refused["error"].as_str().unwrap().starts_with("template:"));
    let draft = |symbol| json!({"guild_id": "1", "config": config(symbol)});
    assert_eq!(
        post("/channels/12/versions", draft("XAUTUSDT")).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    for (symbol, version) in [("XAUTUSDT", 1), ("XAUUSDT", 2)] {
        let saved = post("/channels/11/versions", draft(symbol)).await;
        assert_eq!(saved, (StatusCode::OK, json!({"version": version})));
    }
    let (_, detail) = get("/channels/11").await;
    assert_eq!(detail["channel"]["name"], "signals");
    assert_eq!(detail["channel"]["active_version"], Value::Null);
    assert_eq!(detail["channel"]["latest_version"], 2);
    assert_eq!(detail["versions"][0]["diff"], Value::Null);

    // What a device signs: the exact stored bytes.
    #[derive(serde::Deserialize)]
    struct Stored {
        config: String,
        config_sha256: String,
    }
    let mut read = db
        .query("SELECT config, config_sha256, version FROM copier_configs ORDER BY version")
        .await?
        .check()?;
    let stored: Vec<Stored> = read.take_serde(0)?;
    let raw = Request::builder()
        .uri(format!("{BASE}/channels/11"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())?;
    let raw = app.clone().oneshot(raw).await?;
    let raw = axum::body::to_bytes(raw.into_body(), 1 << 20).await?;
    assert!(std::str::from_utf8(&raw)?.contains(&stored[0].config));

    let me = Request::builder()
        .uri("/v1/auth/me")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())?;
    let me = json_body(app.clone().oneshot(me).await?).await;
    let id = |key: &str| -> Uuid { me[key].as_str().unwrap().parse().unwrap() };
    let (user_id, device_id) = (id("user_id"), id("device_id"));
    let nothing = hex::encode(sha2::Sha256::digest(b""));
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let approval = |version: usize, seen: &str| CopierConfigApproval {
        request_id: Uuid::now_v7(),
        nonce_hex: hex::encode(rand::random::<[u8; 32]>()),
        user_id,
        device_id,
        issued_at: now,
        expires_at: now + 120,
        operation: ConfigOperation::new(
            "11".into(),
            version as u32,
            stored[version - 1].config.as_bytes(),
            seen.into(),
        ),
    };
    let sign = |approval: &CopierConfigApproval, key: &SigningKey| {
        let signature = key.sign(&approval.message().unwrap());
        approval
            .signed_request(&hex::encode(signature.to_bytes()))
            .unwrap()
    };
    let first = approval(1, &nothing);
    let good = sign(&first, &signing);

    // Off refuses a well-formed write as well.
    for (path, body) in [
        (
            "/channels/11/preview",
            json!({"days": 7, "config": config("XAUTUSDT")}),
        ),
        ("/channels/11/versions", draft("XAUTUSDT")),
        ("/channels/11/approve", good.clone()),
    ] {
        let (status, _) = call(&off, &token, ("POST", path), Some(body)).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}");
    }

    // Each of these breaks one rule.
    let wrong_key = sign(&first, &SigningKey::from_bytes(&rand::random()));
    let mut other_version = good.clone();
    other_version["operation"]["version"] = json!(2);
    let mut other_state = approval(1, &stored[1].config_sha256);
    other_state.request_id = Uuid::now_v7();
    let old = CopierConfigApproval {
        issued_at: now - 200,
        expires_at: now - 80,
        ..first.clone()
    };
    let mut elsewhere = first.clone();
    elsewhere.operation.channel_id = "12".into();
    for (body, expected) in [
        (wrong_key, StatusCode::FORBIDDEN),
        (other_version, StatusCode::BAD_REQUEST),
        (sign(&other_state, &signing), StatusCode::CONFLICT),
        (sign(&old, &signing), StatusCode::CONFLICT),
        (sign(&elsewhere, &signing), StatusCode::BAD_REQUEST),
    ] {
        let (status, body) = post("/channels/11/approve", body).await;
        assert_eq!(status, expected, "{body}");
    }
    // Signed by the first device, sent with the session of another.
    let route = ("POST", "/channels/11/approve");
    let stolen = call(&app, &other_token, route, Some(good.clone())).await;
    assert_eq!(stolen.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        get("/channels/11").await.1["channel"]["active_version"],
        Value::Null
    );

    let (status, body) = post("/channels/11/approve", good.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, detail) = get("/channels/11").await;
    assert_eq!(detail["channel"]["active_version"], 1);
    assert_eq!(detail["channel"]["approval_valid"], true);
    assert_eq!(
        detail["versions"][0]["diff"],
        json!([{"field": "symbols.simulation.XAUUSD", "from": "XAUTUSDT", "to": "XAUUSDT"}])
    );
    assert_eq!(detail["versions"][1]["diff"], json!([]));

    // The active version stays in the list when many newer drafts exist.
    for _ in 0..20 {
        let draft = store::Draft {
            channel_id: "11".into(),
            guild_id: "1".into(),
            name: "signals".into(),
            parent_version: Some(1),
            author: store::Author::Jarvis,
            config: stored[1].config.clone(),
            changed_by: "test".into(),
        };
        store::insert_version(&db, &draft).await?;
    }
    let (_, detail) = get("/channels/11").await;
    assert_eq!(detail["channel"]["latest_version"], 22);
    let listed = detail["versions"].as_array().unwrap().iter();
    let listed: Vec<_> = listed.map(|v| v["version"].as_u64().unwrap()).collect();
    assert_eq!(listed, (4..=22).rev().chain([1]).collect::<Vec<_>>());

    // Stopped without a signature, and the used approval does not start it.
    let stop = ("DELETE", "/channels/11");
    assert_eq!(call(&app, &token, stop, None).await.0, StatusCode::OK);
    let (status, _) = post("/channels/11/approve", good).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        get("/channels").await.1["channels"][0]["approval_valid"],
        false
    );
    let again = sign(&approval(1, &nothing), &signing);
    assert_eq!(
        post("/channels/11/approve", again.clone()).await.0,
        StatusCode::OK
    );
    let valid = || async { get("/channels").await.1["channels"][0]["approval_valid"].clone() };
    assert_eq!(valid().await, true);

    // Changed config rows alone do not make a config count: another version,
    // or another document, with or without fitting hashes. Nor does a revoked
    // device. Replacing the device key itself is not covered: Core trusts the
    // key in the database.
    let tamper = |query: String| {
        let db = db.clone();
        async move { db.query(query).await.and_then(|r| r.check()).map(drop) }
    };
    tamper("UPDATE copier_channels SET active_version = 2".into()).await?;
    assert_eq!(valid().await, false);
    tamper("UPDATE copier_channels SET active_version = 1".into()).await?;
    assert_eq!(valid().await, true);
    let (from, to) = (&stored[0], &stored[1]);

    // A trade's own version reads its follow-ups, also after a stop. A version
    // nobody approved does not.
    assert_eq!(call(&app, &token, stop, None).await.0, StatusCode::OK);
    assert!(ApprovedConfig::load(&db, "11").await.unwrap().is_none());
    let exit = |version| ExitConfig::load(&db, "11", version);
    assert_eq!(exit(1).await.unwrap().version(), 1);
    assert!(matches!(exit(2).await, Err(ApprovalError::Invalid)));
    tamper("UPDATE copier_channels SET active_version = 1".into()).await?;
    // Version 1 has two approvals. Entries need the newest, exits any.
    let active = ApprovedConfig::load(&db, "11").await.unwrap().unwrap();
    let posted = |seconds| OffsetDateTime::now_utc() + time::Duration::seconds(seconds);
    assert!(active.covers(posted(6)) && !active.covers(posted(0)));
    tamper(
        "LET $newest = (SELECT id, approved_at FROM copier_approvals \
           ORDER BY approved_at DESC LIMIT 1)[0].id; \
         UPDATE $newest SET signed = '{}'"
            .into(),
    )
    .await?;
    assert_eq!(valid().await, false);
    assert!(exit(1).await.is_ok());
    let newest = json!({"signed": again.to_string()});
    db.query("UPDATE copier_approvals SET signed = $signed WHERE signed = '{}'")
        .bind_vars(newest)
        .await?
        .check()?;
    assert_eq!(valid().await, true);

    let swap = |sha: &str| {
        format!(
            "UPDATE copier_configs SET config = (SELECT VALUE config FROM copier_configs \
             WHERE version = 2)[0], config_sha256 = '{sha}' WHERE version = 1"
        )
    };
    tamper(swap(&from.config_sha256)).await?;
    assert_eq!(valid().await, false);
    assert!(exit(1).await.is_err());
    tamper(format!(
        "{}; UPDATE copier_approvals SET config_sha256 = '{}'",
        swap(&to.config_sha256),
        to.config_sha256
    ))
    .await?;
    assert_eq!(valid().await, false);
    let restore = format!(
        "UPDATE copier_configs SET config = $config, config_sha256 = '{sha}' WHERE version = 1; \
         UPDATE copier_approvals SET config_sha256 = '{sha}'",
        sha = from.config_sha256
    );
    db.query(restore)
        .bind_vars(json!({"config": from.config}))
        .await?
        .check()?;
    assert_eq!(valid().await, true);
    jarvis_identity::revoke_device(&db, device_id).await?;
    let listed = call(&app, &other_token, ("GET", "/channels"), None).await.1;
    assert_eq!(listed["channels"][0]["approval_valid"], false);
    assert!(matches!(exit(1).await, Err(ApprovalError::Denied)));

    // No message text anywhere in the database.
    let mut rows = db
        .query("SELECT VALUE event + ' ' + outcome + ' ' + (detail ?? '') FROM security_audit")
        .query("SELECT VALUE config FROM copier_configs")
        .query("SELECT VALUE id FROM copier_signals")
        .await?
        .check()?;
    let audit: Vec<String> = rows.take_serde(0)?;
    let configs: Vec<String> = rows.take_serde(1)?;
    let signals: Vec<Value> = rows.take_serde(2)?;
    assert!(!audit
        .iter()
        .chain(&configs)
        .any(|t| t.contains(SECRET_TEXT)));
    assert!(signals.is_empty());
    for event in [
        "copier.config.draft saved 11:1",
        "copier.config.approve denied 11:1",
        "copier.config.approve approved 11:1",
        "copier.channel.deactivate inactive 11",
    ] {
        assert!(audit.iter().any(|row| row == event), "{event}: {audit:?}");
    }
    Ok(())
}
