//! The broker routes over HTTP with a fake broker that keeps what it is sent.

use std::sync::Mutex;

use jarvis_api::copier::broker::BrokerClient;

use super::*;

const SHA: &str = "abababababababababababababababababababababababababababababababab";

fn environment(production: bool) -> Value {
    let trade = |id: usize| {
        json!({
            "strategy_id": "dc-11", "message_id": id.to_string(), "symbol": "XAUTUSDT",
            "side": "LONG", "phase": "open", "reconciling": false,
            "entries_resting": false, "protected": true,
            "filled": "1", "remaining": "1", "entry": "2450", "stop_loss": "2400",
            "moving_stop_to": null, "take_profits": ["2500"], "leverage": 5,
            "opened_at_ms": 1, "closed_at_ms": null, "realized_pnl": null, "issue": null,
        })
    };
    json!({
        "available": true, "credentials": true, "halted": production,
        "flatten_pending": false, "halt_persisted": true, "reset": false,
        "halt_sha256": SHA, "reconciled": true,
        "account": {
            "balance": production.then(|| json!({
                "equity": "1000", "available": "900", "read_at_ms": 5,
            })),
            "pnl_24h": "-10", "pnl_7d": "0", "daily_used": "15", "weekly_used": "20",
        },
        "strategies": [{
            "id": "dc-11", "enabled": true, "environment": "simulation",
            "expires_at_ms": 9, "mandate_sha256": SHA, "disabled_reason": null,
        }],
        "trades": (0..if production { 101 } else { 1 }).map(trade).collect::<Vec<_>>(),
    })
}

type Sent = Arc<Mutex<Vec<String>>>;

/// Answers each request as the broker does, except for the errors asked for.
fn fake_broker(dir: &std::path::Path) -> (BrokerClient, Sent) {
    let socket = dir.join("broker.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let sent = Sent::default();
    let keep = sent.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            let _ = BufReader::new(read).read_line(&mut line).await;
            let request: Value = serde_json::from_str(&line).unwrap_or_default();
            keep.lock().unwrap().push(line);
            let halt = |halted: bool| {
                let state = json!({
                    "halted": halted, "flatten_pending": request["flatten"] == true,
                    "persisted": request["environment"] != "simulation",
                });
                json!({"ok": {"simulation": state, "production": state}})
            };
            let answer = match request["kind"].as_str().unwrap_or_default() {
                "status" => json!({"ok": {
                    "version": "1", "live_enabled": true, "issues": ["ledger_reset"],
                    "simulation": environment(false), "production": environment(true),
                }}),
                "halt" if request["environment"] == "production" => {
                    json!({"error": {"code": "timeout"}})
                }
                "halt" => halt(true),
                "resume" if request["signed"]["operation"]["environment"] == "production" => {
                    json!({"error": {"code": "environment_not_enabled"}})
                }
                "resume" => halt(false),
                "set_mandate" => json!({"ok": {
                    "id": "dc-11", "enabled": true, "environment": "simulation",
                    "expires_at_ms": 9, "mandate_sha256": SHA, "disabled_reason": null,
                }}),
                "mandate" => json!({"ok": {"mandate": null, "mandate_sha256": SHA}}),
                "symbols" => json!({"ok": {"symbols": []}}),
                _ => json!({"error": {"code": "invalid_request"}}),
            };
            let _ = write.write_all(format!("{answer}\n").as_bytes()).await;
        }
    });
    // SAFETY: geteuid has no preconditions.
    let client = BrokerClient::new(socket, unsafe { libc::geteuid() });
    (client, sent)
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn the_broker_routes_relay_and_report() -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    let ns = format!("copier_broker_{}", Uuid::now_v7().simple());
    jarvis_store::testing::use_scratch(&db, ns, "core").await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let dir = tempfile::tempdir()?;
    let (client, sent) = fake_broker(dir.path());
    // No ingest: the broker does not need it.
    let mut state = state(db.clone(), None).await;
    state.copier_broker = Some(Arc::new(client));
    let (ingest, copier) = real_ingest(dir.path());
    let mut with_ingest = state.clone();
    with_ingest.copier = Some(Arc::new(copier));
    let (app, with_ingest) = (build_router(state), build_router(with_ingest));
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let get = |path: &'static str| call(&app, &token, ("GET", path), None);
    let post = |path: &'static str, body: Value| call(&app, &token, ("POST", path), Some(body));
    let last = || sent.lock().unwrap().last().cloned().unwrap_or_default();
    let count = || sent.lock().unwrap().len();

    // Every part as the app reads it.
    let (status, report) = get("/status").await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["enabled"], true);
    assert_eq!(report["live_enabled"], true);
    assert_eq!(report["reader"], Value::Null);
    assert_eq!(
        report["issues"],
        json!(["ingest_off", "ledger_reset", "trades_not_all_listed"])
    );
    let live = &report["production"];
    assert_eq!(live["halted"], true);
    assert_eq!(live["halt_sha256"], SHA);
    assert_eq!(live["trades"].as_array().map(Vec::len), Some(100));
    assert_eq!(live["account"]["equity"], "1000");
    assert_eq!(live["account"]["daily_used_pct"], "1.50");
    assert_eq!(live["account"]["as_of_ms"], 5);
    let play = &report["simulation"];
    assert_eq!(play["account"]["equity"], Value::Null);
    assert_eq!(play["account"]["weekly_used_pct"], Value::Null);
    assert_eq!(play["account"]["pnl_24h"], "-10");
    assert_eq!(play["trades"][0]["side"], "LONG");
    // Only the mandate route gives this hash, together with the mandate.
    assert_eq!(play["strategies"][0]["mandate_sha256"], Value::Null);

    // The reader, and whether it follows what is active.
    let reader = || async {
        let (_, report) = call(&with_ingest, &token, ("GET", "/status"), None).await;
        report["reader"].clone()
    };
    let unapplied = |reader: &Value| {
        let issues = reader["issues"].as_array().unwrap();
        issues.contains(&json!("channel_list_not_applied"))
    };
    assert!(reader().await["state"].is_string());
    assert!(!unapplied(&reader().await));
    store::insert_version(
        &db,
        &store::Draft {
            channel_id: "11".into(),
            guild_id: "1".into(),
            name: "signals".into(),
            parent_version: None,
            author: store::Author::Owner,
            config: jarvis_api::copier::config::Config::parse(&config("XAUTUSDT").to_string())?
                .canonical()?,
            changed_by: "test".into(),
        },
    )
    .await?;
    db.query("UPDATE copier_channels SET active_version = 1")
        .await?
        .check()?;
    assert!(unapplied(&reader().await));
    drop(ingest);

    // A halt, for both or one; one without an answer is unknown.
    let (status, halted) = post("/halt", json!({"flatten": true})).await;
    assert_eq!(status, StatusCode::OK, "{halted}");
    assert_eq!(
        halted["production"],
        json!({"halted": true, "flatten_pending": true, "persisted": true})
    );
    let request: Value = serde_json::from_str(&last())?;
    assert_eq!(
        request,
        json!({"kind": "halt", "flatten": true, "environment": null})
    );
    let live = json!({"environment": "production", "flatten": false});
    let (status, refused) = post("/halt", live).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert!(refused["error"].as_str().unwrap().contains("unknown"));
    // One the broker could not save yet holds, but is not recorded as done.
    let (status, unsaved) = post(
        "/halt",
        json!({"environment": "simulation", "flatten": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unsaved["simulation"]["persisted"], false);
    // The audit does not hold up the answer, so the order is not fixed.
    let halts = eventually("the halts are in the audit", || async {
        let mut rows = db
            .query("SELECT VALUE outcome + ' ' + detail FROM security_audit WHERE event = 'copier.halt'")
            .await
            .and_then(|r| r.check())
            .unwrap();
        let mut rows: Vec<String> = rows.take_serde(0).unwrap();
        rows.sort();
        (rows.len() == 3).then_some(rows)
    })
    .await;
    assert_eq!(
        halts,
        [
            "halted both:flatten=true",
            "halted_unsaved simulation:flatten=false",
            "unknown production:flatten=false"
        ]
    );
    let before = count();
    let typo = json!({"enviroment": "production", "flatten": false});
    assert!(post("/halt", typo).await.0.is_client_error());
    assert!(post("/halt", json!({})).await.0.is_client_error());

    // What a device signed reaches the broker byte for byte.
    let me = Request::builder()
        .uri("/v1/auth/me")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())?;
    let me = json_body(app.clone().oneshot(me).await?).await;
    let signed = |device: &Value, operation: Value| {
        json!({
            "request_id": Uuid::now_v7(), "nonce_hex": SHA,
            "user_id": me["user_id"], "device_id": device,
            "issued_at": "2027-01-01T00:00:00Z", "expires_at": "2027-01-01T00:01:00Z",
            "operation": operation, "signature_hex": "cd".repeat(64),
        })
    };
    let device = &me["device_id"];
    let lift = |environment| json!({"environment": environment, "expected_state_sha256": SHA});
    let limits = json!({
        "strategy_id": "dc-11", "expected_state_sha256": SHA,
        "mandate": jarvis_copier_protocol::Mandate::with_defaults(
            jarvis_copier_protocol::Environment::Simulation, 9, vec!["XAUTUSDT".into()],
        ),
    });
    let elsewhere = json!(Uuid::now_v7());
    for (path, body) in [
        ("/resume", signed(&elsewhere, lift("simulation"))),
        ("/mandates", signed(&elsewhere, limits.clone())),
        ("/resume", signed(device, limits.clone())),
        ("/mandates", signed(device, lift("simulation"))),
        ("/mandates", json!({})),
    ] {
        let (status, _) = post(path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
    assert_eq!(count(), before, "none of these was sent");

    let body = signed(device, lift("simulation"));
    let (status, resumed) = post("/resume", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["simulation"]["halted"], false);
    assert_eq!(
        last(),
        format!("{{\"kind\":\"resume\",\"signed\":{body}}}\n")
    );
    let (status, refused) = post("/resume", signed(device, lift("production"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    let body = signed(device, limits);
    let (status, set) = post("/mandates", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(set["id"], "dc-11");
    assert_eq!(set["environment"], "simulation");
    assert_eq!(set["enabled"], true);
    assert_eq!(set["expires_at_ms"], 9);
    assert_eq!(
        last(),
        format!("{{\"kind\":\"set_mandate\",\"signed\":{body}}}\n")
    );

    let before = count();
    let (status, read) = get("/mandates/dc-11/simulation").await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read, json!({"mandate": null, "mandate_sha256": SHA}));
    assert_eq!(count(), before + 1, "both come from one read");
    for path in ["/mandates/DC-11/simulation", "/mandates/dc-11/live"] {
        assert_eq!(get(path).await.0, StatusCode::BAD_REQUEST, "{path}");
    }
    assert_eq!(
        get("/symbols?environment=simulation").await.1,
        json!({"symbols": []})
    );

    // Without a broker the report says so and claims nothing.
    std::fs::remove_file(dir.path().join("broker.sock"))?;
    let (status, report) = get("/status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(report["simulation"], Value::Null);
    assert_eq!(report["production"], Value::Null);
    assert_eq!(
        report["issues"],
        json!(["ingest_off", "broker_unavailable"])
    );
    let (status, _) = post("/halt", json!({"flatten": false})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let kinds = sent.lock().unwrap().clone();
    assert!(!kinds
        .iter()
        .any(|line| line.contains(r#""kind":"open""#) || line.contains(r#""kind":"followup""#)));
    Ok(())
}
