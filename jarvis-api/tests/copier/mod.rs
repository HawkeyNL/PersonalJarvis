//! Copier setup over HTTP with a fake signal ingest: who may call it, what an
//! approval has to be, and that an approval is checked again on every load.

use super::*;
use jarvis_api::copier::config::{ApprovalError, ApprovedConfig, ExitConfig};
use jarvis_api::copier::{broker::BrokerClient, ingest::IngestClient, store, Copier};
use jarvis_client_core::copier::{ConfigOperation, CopierConfigApproval};
use time::OffsetDateTime;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

mod broker;
mod worker;

const BASE: &str = "/v1/trading/copier";
const SECRET_TEXT: &str = "buy gold sl 2400 tp 2500";

const ROUTES: [(&str, &str); 15] = [
    ("GET", "/guilds"),
    ("GET", "/guilds/1/channels"),
    ("GET", "/channels"),
    ("GET", "/channels/11"),
    ("GET", "/channels/11/history?days=7"),
    ("POST", "/channels/11/preview"),
    ("POST", "/channels/11/versions"),
    ("POST", "/channels/11/approve"),
    ("DELETE", "/channels/11"),
    ("GET", "/status"),
    ("GET", "/symbols?environment=simulation"),
    ("GET", "/mandates/dc-11/simulation"),
    ("POST", "/halt"),
    ("POST", "/resume"),
    ("POST", "/mandates"),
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
    let (off, app) = (build_router(off), build_router(on.clone()));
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
        ("/halt", json!({"flatten": true})),
        ("/resume", good.clone()),
        ("/mandates", good.clone()),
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

    // With a broker it starts again only after the broker confirmed that no
    // entry order of it is left.
    let mut trading = on;
    trading.copier_broker = Some(Arc::new(BrokerClient::new("/nowhere", 0)));
    let trading = build_router(trading);
    let entry = store::NewDispatch {
        id: "simulation:21".into(),
        message_id: "21".into(),
        channel_id: "11".into(),
        environment: store::Environment::Simulation,
        config_version: 1,
        intent: serde_json::from_value(json!({
            "instrument": "XAUUSD", "side": "buy", "entry": "market", "sl": "2400", "tps": ["2500"],
        }))?,
        edited_at: None,
    };
    assert!(store::add_entry(&db, &entry).await?);
    let sent_at = OffsetDateTime::now_utc();
    assert!(store::mark_sent(&db, &entry.id, sent_at).await?);
    let again = sign(&approval(1, &nothing), &signing);
    let approve = ("POST", "/channels/11/approve");
    let restart = || call(&trading, &token, approve, Some(again.clone()));
    let (status, body) = restart().await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // The app knows it by the code, and before that by how the text starts.
    assert_eq!(body["code"], "stop_pending");
    let text = body["error"].as_str().unwrap();
    assert!(text.starts_with("the last stop is not finished"), "{text}");
    let (_, stopped) = call(&trading, &token, stop, None).await;
    assert_eq!(stopped["status"], "inactive");
    assert_eq!(
        stopped["simulation"],
        json!({
            "entries_in_flight": 1, "resting_entries_cancelled": false, "order_unresolved": false,
        })
    );
    assert_eq!(stopped["production"]["resting_entries_cancelled"], true);
    let stops =
        || async { call(&trading, &token, ("GET", "/status"), None).await.1["stops"].clone() };
    assert_eq!(stops().await[0]["channel_id"], "11");
    let settled = store::Settled {
        result: "accepted",
        reason: None,
        trade: Some(r#"{"phase":"open","entries_resting":true}"#),
    };
    assert!(store::settle(&db, &entry.id, &settled, sent_at).await?);
    assert_eq!(restart().await.0, StatusCode::CONFLICT);
    let gone = r#"{"phase":"open","entries_resting":false}"#;
    let asked = OffsetDateTime::now_utc();
    assert!(store::update_trade(&db, &entry.id, gone, asked).await?);
    assert_eq!(stops().await, json!([]));
    assert_eq!(restart().await.0, StatusCode::OK);
    assert_eq!(call(&app, &token, stop, None).await.0, StatusCode::OK);
    db.query("DELETE copier_dispatches").await?.check()?;
    let again = sign(&approval(1, &nothing), &signing);
    assert_eq!(
        post("/channels/11/approve", again.clone()).await.0,
        StatusCode::OK
    );
    let valid = || async { get("/channels").await.1["channels"][0]["approval_valid"].clone() };
    assert_eq!(valid().await, true);

    // Changed config rows alone do not make a config count: another version,
    // or another document, with or without fitting hashes. Nor does a revoked
    // device, but for open trades. Replacing the device key itself is not covered: Core trusts the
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
    let active = || ApprovedConfig::load(&db, "11");
    assert!(matches!(active().await, Err(ApprovalError::Revoked)));
    // Trades that are open still read their follow-ups with it, unless the
    // approval came after the revocation, whatever time it says itself.
    assert_eq!(exit(1).await.unwrap().version(), 1);
    let stored_at = |shift: &str| {
        tamper(format!(
            "UPDATE copier_approvals SET approved_at = approved_at {shift} 1h"
        ))
    };
    stored_at("+").await?;
    assert!(matches!(exit(1).await, Err(ApprovalError::Denied)));
    stored_at("-").await?;
    assert!(exit(1).await.is_ok());
    // A bad signature stays one, also in the name of a revoked device.
    let mut forged = again.clone();
    forged["signature_hex"] = "00".repeat(64).into();
    db.query("UPDATE copier_approvals SET signed = $signed")
        .bind_vars(json!({"signed": forged.to_string()}))
        .await?
        .check()?;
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

/// Poll until `check` gives a value.
async fn eventually<T, F: std::future::Future<Output = Option<T>>>(
    what: &str,
    check: impl FnMut() -> F,
) -> T {
    within(30, what, check).await
}

/// Also ends a check that never answers.
async fn within<T, F: std::future::Future<Output = Option<T>>>(
    seconds: u64,
    what: &str,
    mut check: impl FnMut() -> F,
) -> T {
    let checks = async {
        loop {
            if let Some(value) = check().await {
                return value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let limit = std::time::Duration::from_secs(seconds);
    let done = tokio::time::timeout(limit, checks).await;
    done.unwrap_or_else(|_| panic!("never happened: {what}"))
}

/// The ingest's real server and event ring, without Discord behind it.
fn real_ingest(dir: &std::path::Path) -> (Arc<jarvis_signal_ingest::gateway::Shared>, Copier) {
    use jarvis_signal_ingest::{gateway::Shared, server};
    let socket = dir.join("ingest.sock");
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let shared = Arc::new(Shared::new(None, vec![], dir.into(), false));
    let listener = server::bind(&socket).unwrap();
    let never = std::future::pending();
    tokio::spawn(server::serve(listener, shared.clone(), uid, never));
    (shared, Copier::new(IngestClient::new(socket, uid)))
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn the_reader_records_links_and_marks_what_it_missed(
) -> Result<(), Box<dyn std::error::Error>> {
    use jarvis_api::copier::{config::Config, reader};
    use jarvis_signal_ingest::{EventKind, GapReason, Message, Snowflake};

    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    let ns = format!("copier_reader_{}", Uuid::now_v7().simple());
    jarvis_store::testing::use_scratch(&db, ns, "core").await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let dir = tempfile::tempdir()?;
    let (ingest, copier) = real_ingest(dir.path());
    let copier = Arc::new(copier);
    let mut on = state(db.clone(), None).await;
    on.copier = Some(copier.clone());
    let app = build_router(on);
    let signing = SigningKey::from_bytes(&rand::random());
    let (token, _) = enroll_login(&app, &signing).await;

    // Channel 11 gets an approved version, 12 only a draft.
    let document = Config::parse(&config("XAUTUSDT").to_string())?.canonical()?;
    for channel in ["11", "12"] {
        let draft = store::Draft {
            channel_id: channel.into(),
            guild_id: "1".into(),
            name: "signals".into(),
            parent_version: None,
            author: store::Author::Owner,
            config: document.clone(),
            changed_by: "test".into(),
        };
        store::insert_version(&db, &draft).await?;
    }
    let running = reader::start(db.clone(), copier.clone());
    let me = Request::builder()
        .uri("/v1/auth/me")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())?;
    let me = json_body(app.clone().oneshot(me).await?).await;
    let id = |key: &str| -> Uuid { me[key].as_str().unwrap().parse().unwrap() };
    let now = OffsetDateTime::now_utc();
    let approval = CopierConfigApproval {
        request_id: Uuid::now_v7(),
        nonce_hex: hex::encode(rand::random::<[u8; 32]>()),
        user_id: id("user_id"),
        device_id: id("device_id"),
        issued_at: now.unix_timestamp(),
        expires_at: now.unix_timestamp() + 120,
        operation: ConfigOperation::new(
            "11".into(),
            1,
            document.as_bytes(),
            hex::encode(sha2::Sha256::digest(b"")),
        ),
    };
    let signature = hex::encode(signing.sign(&approval.message()?).to_bytes());
    let signed = approval.signed_request(&signature)?;
    let route = ("POST", "/channels/11/approve");
    assert_eq!(
        call(&app, &token, route, Some(signed)).await.0,
        StatusCode::OK
    );

    // The ingest follows the active channel, whose gap was saved first and
    // ends later than the call can take.
    let followed = |ingest: &Arc<jarvis_signal_ingest::gateway::Shared>| {
        let ids = ingest.channels.borrow();
        ids.iter()
            .map(|channel| channel.channel_id.to_string())
            .collect::<Vec<_>>()
    };
    eventually("channel 11 is followed", || async {
        (followed(&ingest) == ["11"]).then_some(())
    })
    .await;
    #[derive(serde::Deserialize, Debug)]
    struct SavedGap {
        seq: u64,
        #[serde(with = "time::serde::rfc3339")]
        at: OffsetDateTime,
    }
    let gap = || async {
        let mut found = db
            .query("SELECT seq, at FROM copier_gaps WHERE record::id(id) = '11'")
            .await
            .and_then(|r| r.check())
            .unwrap();
        let mut found: Vec<SavedGap> = found.take_serde(0).unwrap();
        found.pop()
    };
    let added = gap().await.ok_or("no gap")?;
    assert!(added.at > now + time::Duration::seconds(9), "{added:?}");

    // Posted well after that gap.
    let snowflake = |id: u64| Snowflake::try_from(id.to_string()).unwrap();
    let message = |id: u64, author: u64, content: &str| Message {
        message_id: snowflake(id),
        channel_id: snowflake(11),
        guild_id: snowflake(1),
        author_id: Some(snowflake(author)),
        content: Some(content.into()),
        content_truncated: false,
        reply_to: None,
        forwarded: false,
        created_at_ms: (now.unix_timestamp() + 60 + id as i64) * 1000,
        edited_at_ms: None,
        has_attachments: Some(false),
    };
    const MOVE: &str = "sl to entry";
    let handled = |seq: u64| {
        let db = &db;
        async move {
            eventually(&format!("seq {seq} is handled"), || async {
                let cursor = store::cursor(db).await.unwrap()?;
                (cursor.seq == seq).then_some(cursor)
            })
            .await
        }
    };
    let signal = |id: &'static str| {
        let db = &db;
        async move { store::signal(db, id).await.unwrap() }
    };
    let link = |id: &'static str| {
        let signal = signal(id);
        async move {
            let signal = signal.await.expect("a stored signal").signal;
            (signal.target_message_id, signal.reason)
        }
    };
    let to = |entry: &str| (Some(entry.to_string()), None);
    let none = |reason: &str| (None, Some(reason.to_string()));
    let hub = &ingest.hub;

    hub.publish(EventKind::Create, false, message(21, 31, SECRET_TEXT));
    hub.publish(EventKind::Create, false, message(22, 99, SECRET_TEXT));
    hub.publish(EventKind::Create, false, message(23, 31, MOVE));
    // An edit that names no author, and a gap in another channel.
    hub.publish(
        EventKind::Update,
        false,
        Message {
            author_id: None,
            edited_at_ms: Some(now.unix_timestamp() * 1000 + 90_000),
            ..message(21, 31, "never mind")
        },
    );
    hub.gap(GapReason::BackfillIncomplete, snowflake(12));
    hub.publish(EventKind::Create, false, message(24, 31, MOVE));
    handled(6).await;
    let entry = signal("21").await.ok_or("no entry")?;
    assert_eq!(entry.kind, store::SignalKind::Entry);
    assert_eq!((entry.signal.seq, entry.signal.config_version), (1, 1));
    assert!(entry.edit_outcome.is_some());
    assert_eq!(signal("22").await, None);
    assert_eq!(link("23").await, to("21"));
    assert_eq!(link("24").await, to("21"));

    // A gap in this channel: only a reply still finds the entry.
    hub.gap(GapReason::Undecodable, snowflake(11));
    hub.publish(EventKind::Create, false, message(25, 31, MOVE));
    hub.publish(
        EventKind::Create,
        false,
        Message {
            reply_to: Some(snowflake(21)),
            ..message(26, 31, MOVE)
        },
    );
    handled(9).await;
    assert_eq!(link("25").await, none("gap"));
    assert_eq!(link("26").await, to("21"));

    // A message the database refuses is skipped after a few tries, as a gap.
    db.query(
        "DEFINE EVENT refuse ON copier_signals WHEN record::id($after.id) = '28' \
         THEN { THROW 'refused' }",
    )
    .await?
    .check()?;
    hub.publish(EventKind::Create, false, message(27, 31, SECRET_TEXT));
    hub.publish(EventKind::Create, false, message(28, 31, SECRET_TEXT));
    hub.publish(EventKind::Create, false, message(29, 31, MOVE));
    handled(12).await;
    assert_eq!(signal("28").await, None);
    assert_eq!(link("29").await, none("gap"));

    // What arrives while Core is down is read afterwards, once.
    running.abort();
    hub.publish(EventKind::Create, false, message(30, 31, SECRET_TEXT));
    hub.publish(EventKind::Create, false, message(31, 31, MOVE));
    let running = reader::start(db.clone(), copier.clone());
    handled(14).await;
    assert_eq!(link("31").await, to("30"));

    // Stopped: no longer followed, and a late message leaves a gap.
    let stop = ("DELETE", "/channels/11");
    assert_eq!(call(&app, &token, stop, None).await.0, StatusCode::OK);
    eventually("no channel is followed", || async {
        followed(&ingest).is_empty().then_some(())
    })
    .await;
    hub.publish(EventKind::Create, false, message(32, 31, SECRET_TEXT));
    let before = handled(15).await;
    assert_eq!(signal("32").await, None);
    assert_eq!(gap().await.ok_or("no gap")?.seq, 15);

    // Another run of the ingest: a gap for every channel, and its list is
    // brought up to date again.
    running.abort();
    db.query("UPDATE copier_channels SET active_version = 1 WHERE record::id(id) = '11'")
        .await?
        .check()?;
    let second = tempfile::tempdir()?;
    let (ingest, copier) = real_ingest(second.path());
    ingest
        .hub
        .publish(EventKind::Create, false, message(33, 31, MOVE));
    let running = reader::start(db.clone(), Arc::new(copier));
    let after = eventually("the new run is read", || async {
        let cursor = store::cursor(&db).await.unwrap()?;
        (cursor.instance_id == ingest.hub.instance_id && cursor.seq == 1).then_some(cursor)
    })
    .await;
    assert!(after.last_gap_at > before.last_gap_at);
    assert_eq!(followed(&ingest), ["11"]);
    assert_eq!(link("33").await, none("gap"));
    running.abort();

    let mut stored = db
        .query("SELECT VALUE outcome + (edit_outcome ?? '') FROM copier_signals")
        .await?
        .check()?;
    let stored: Vec<String> = stored.take_serde(0)?;
    assert!(!stored
        .iter()
        .any(|t| t.contains(SECRET_TEXT) || t.contains("never mind")));
    Ok(())
}
