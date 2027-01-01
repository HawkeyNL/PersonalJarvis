//! From a message in the stream to a trade at the broker and back, with the
//! ingest's real server and a fake broker that keeps a ledger.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use jarvis_api::copier::{broker::BrokerClient, config::Config, reader, worker};
use jarvis_signal_ingest::{EventKind, Message, Snowflake};
use time::Duration;

use super::*;

#[derive(Default)]
struct Ledger {
    /// Every order and follow-up, in order of arrival.
    sent: Vec<Value>,
    /// Trades by message id.
    trades: BTreeMap<String, Value>,
    /// Opens that get no answer until they are taken out.
    held: BTreeSet<String>,
    /// Opens that are answered with this error, once.
    failing: BTreeMap<String, &'static str>,
    /// Opens that go on after their error.
    running: BTreeSet<String>,
    /// From when on the ledger is complete.
    since_ms: u64,
}

type Shared = Arc<Mutex<Ledger>>;

fn trade(id: &str) -> Value {
    json!({
        "strategy_id": "dc-11", "message_id": id, "symbol": "SXAUTUSDT", "side": "LONG",
        "phase": "open", "reconciling": false, "entries_resting": true, "protected": true,
        "filled": "0", "remaining": "0", "entry": "2450", "stop_loss": "2400",
        "moving_stop_to": null, "take_profits": ["2500"], "leverage": 5, "opened_at_ms": 1,
        "closed_at_ms": null, "realized_pnl": null, "issue": null,
    })
}

async fn answer(ledger: Shared, request: Value) -> Value {
    let id = |value: &Value| value["message_id"].as_str().unwrap_or_default().to_owned();
    match request["kind"].as_str().unwrap_or_default() {
        "open" => {
            let id = id(&request["request"]);
            let failure = {
                let mut ledger = ledger.lock().unwrap();
                ledger.sent.push(request.clone());
                ledger.failing.remove(&id)
            };
            if let Some(code) = failure {
                return json!({"error": {"code": code}});
            }
            while ledger.lock().unwrap().held.contains(&id) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let trade = trade(&id);
            ledger.lock().unwrap().trades.insert(id, trade.clone());
            json!({"ok": {"result": "accepted", "trade": trade}})
        }
        "followup" => {
            let mut ledger = ledger.lock().unwrap();
            ledger.sent.push(request.clone());
            let target = request["request"]["target_message_id"]
                .as_str()
                .unwrap_or_default();
            match ledger.trades.get_mut(target) {
                Some(trade) => {
                    trade["entries_resting"] = false.into();
                    json!({"ok": {"result": "applied", "trade": trade, "skipped": []}})
                }
                None => json!({"ok": {"result": "no_open_trade"}}),
            }
        }
        "trade" => {
            let (ledger, id) = (ledger.lock().unwrap(), id(&request));
            json!({"ok": {
                "trade": ledger.trades.get(&id), "ledger_since_ms": ledger.since_ms, "followup_handled": false,
                "running": ledger.held.contains(&id) || ledger.running.contains(&id),
            }})
        }
        "halt" => {
            let state = json!({"halted": true, "flatten_pending": false, "persisted": true});
            json!({"ok": {"simulation": state, "production": state}})
        }
        _ => json!({"error": {"code": "busy"}}),
    }
}

fn ledger_broker(dir: &std::path::Path) -> (BrokerClient, Shared) {
    let socket = dir.join("broker.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let ledger = Shared::default();
    let keep = ledger.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let ledger = keep.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                let _ = BufReader::new(read).read_line(&mut line).await;
                let request = serde_json::from_str(&line).unwrap_or_default();
                let answer = answer(ledger, request).await;
                let _ = write.write_all(format!("{answer}\n").as_bytes()).await;
            });
        }
    });
    // SAFETY: geteuid has no preconditions.
    let client = BrokerClient::new(socket, unsafe { libc::geteuid() });
    (client, ledger)
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn entries_are_sent_once_and_a_stop_cancels_what_rests(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    let ns = format!("copier_worker_{}", Uuid::now_v7().simple());
    jarvis_store::testing::use_scratch(&db, ns, "core").await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let dir = tempfile::tempdir()?;
    let (ingest, copier) = real_ingest(dir.path());
    let (broker, ledger) = ledger_broker(dir.path());
    let (copier, broker) = (Arc::new(copier), Arc::new(broker));
    let mut on = state(db.clone(), None).await;
    on.copier = Some(copier.clone());
    on.copier_broker = Some(broker.clone());
    let (notifier, mut publishes) = crate::account::ntfy_mock().await?;
    let pushes = Arc::new(Mutex::new(Vec::<String>::new()));
    let keep = pushes.clone();
    tokio::spawn(async move {
        while let Some(push) = publishes.recv().await {
            keep.lock().unwrap().push(push);
        }
    });
    let app = build_router(on);
    let signing = SigningKey::from_bytes(&rand::random());
    let (token, _) = enroll_login(&app, &signing).await;

    // The approved config has a contract in production too.
    let mut document = config("SXAUTUSDT");
    document["symbols"]["production"] = json!({"XAUUSD": "XAUTUSDT"});
    let document = Config::parse(&document.to_string())?.canonical()?;
    let draft = store::Draft {
        channel_id: "11".into(),
        guild_id: "1".into(),
        name: "signals".into(),
        parent_version: None,
        author: store::Author::Owner,
        config: document.clone(),
        changed_by: "test".into(),
    };
    store::insert_version(&db, &draft).await?;
    let me = Request::builder()
        .uri("/v1/auth/me")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())?;
    let me = json_body(app.clone().oneshot(me).await?).await;
    let approve = || {
        let id = |key: &str| -> Uuid { me[key].as_str().unwrap().parse().unwrap() };
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let approval = CopierConfigApproval {
            request_id: Uuid::now_v7(),
            nonce_hex: hex::encode(rand::random::<[u8; 32]>()),
            user_id: id("user_id"),
            device_id: id("device_id"),
            issued_at: now,
            expires_at: now + 120,
            operation: ConfigOperation::new(
                "11".into(),
                1,
                document.as_bytes(),
                hex::encode(sha2::Sha256::digest(b"")),
            ),
        };
        let signature = signing.sign(&approval.message().unwrap());
        let signed = approval
            .signed_request(&hex::encode(signature.to_bytes()))
            .unwrap();
        call(&app, &token, ("POST", "/channels/11/approve"), Some(signed))
    };
    assert_eq!(approve().await.0, StatusCode::OK);
    // A message counts only when it was surely posted after the approval.
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;

    let snowflake = |id: u64| Snowflake::try_from(id.to_string()).unwrap();
    let message = |id: u64| Message {
        message_id: snowflake(id),
        channel_id: snowflake(11),
        guild_id: snowflake(1),
        author_id: Some(snowflake(31)),
        content: Some(SECRET_TEXT.into()),
        content_truncated: false,
        reply_to: None,
        forwarded: false,
        created_at_ms: OffsetDateTime::now_utc().unix_timestamp() * 1000,
        edited_at_ms: None,
        has_attachments: Some(false),
    };
    let post = |id: u64| ingest.hub.publish(EventKind::Create, false, message(id));
    let delete = |id: u64| ingest.hub.publish(EventKind::Delete, false, message(id));
    let row = |id: &'static str| {
        let db = &db;
        async move {
            let (message, _) = id.split_once('-').unwrap_or((id, ""));
            let rows = store::dispatches(db, &[message.to_owned()]).await.unwrap();
            let row = rows
                .into_iter()
                .find(|r| r.id == format!("simulation:{id}"));
            row.map(|row| (row.result, row.reason.unwrap_or_default()))
        }
    };
    let becomes = |id: &'static str, result: &'static str, reason: &'static str| async move {
        eventually(&format!("{id} is {result} {reason}"), || async {
            (row(id).await? == (result.to_owned(), reason.to_owned())).then_some(())
        })
        .await
    };
    let opened = || -> Vec<String> {
        let ledger = ledger.lock().unwrap();
        let sent = ledger.sent.iter().filter(|r| r["kind"] == "open");
        sent.map(|r| r["request"]["message_id"].as_str().unwrap().to_owned())
            .collect()
    };
    let hold = |id: &str| ledger.lock().unwrap().held.insert(id.into());
    let release = |id: &str| ledger.lock().unwrap().held.remove(id);
    let arrives = |id: &'static str| async move {
        eventually(&format!("{id} is at the broker"), || async {
            opened().iter().any(|sent| sent == id).then_some(())
        })
        .await
    };

    // Posted and deleted while Core was down: the deletion is known first.
    // One that was fetched afterwards, or is old, is no entry either.
    post(39);
    delete(39);
    ingest.hub.publish(EventKind::Create, true, message(38));
    let old = OffsetDateTime::now_utc() - Duration::seconds(700);
    ingest.hub.publish(
        EventKind::Create,
        false,
        Message {
            created_at_ms: old.unix_timestamp() * 1000,
            ..message(37)
        },
    );
    // Sent by a Core that then stopped: only asked about, as its text is gone.
    let sent_before = store::NewDispatch {
        id: "simulation:36".into(),
        message_id: "36".into(),
        channel_id: "11".into(),
        environment: store::Environment::Simulation,
    };
    assert!(store::add_entry(&db, &sent_before).await?);
    assert!(store::mark_sent(&db, &sent_before.id, OffsetDateTime::now_utc()).await?);
    let resting = trade("36");
    ledger.lock().unwrap().trades.insert("36".into(), resting);
    worker::start(db.clone(), copier.clone(), broker, notifier);
    reader::start(db.clone(), copier.clone());
    post(41);
    becomes("41", "accepted", "").await;
    assert_eq!(opened(), ["41"]);
    becomes("36", "accepted", "").await;
    becomes("39", "skipped", "deleted").await;
    assert_eq!(row("38").await, None);
    assert_eq!(row("37").await.ok_or("no row")?.0, "skipped");
    let first = ledger.lock().unwrap().sent[0]["request"].clone();
    assert_eq!(first["strategy_id"], "dc-11");
    assert_eq!(first["intent"]["instrument"], "SXAUTUSDT");

    // A slow answer holds up the next entries, not the reader: an edit takes
    // the place of its queued entry and a deleted one is dropped.
    hold("42");
    post(42);
    arrives("42").await;
    post(43);
    becomes("43", "pending", "").await;
    let edited_at = (OffsetDateTime::now_utc().unix_timestamp() + 1) * 1000;
    ingest.hub.publish(
        EventKind::Update,
        false,
        Message {
            content: Some("buy gold sl 2410 tp 2500".into()),
            edited_at_ms: Some(edited_at),
            ..message(43)
        },
    );
    becomes("43", "skipped", "superseded").await;
    post(44);
    delete(44);
    becomes("44", "skipped", "deleted").await;
    assert_eq!(opened(), ["41", "42"]);
    release("42");
    becomes("42", "accepted", "").await;
    arrives("43").await;
    let edited = ledger.lock().unwrap().sent[2]["request"].clone();
    assert_eq!(edited["intent"]["sl"], "2410");
    assert_eq!(edited["edited_at_ms"], edited_at);

    // An error after the orders were sent, and a timeout of an order that never
    // opened. Only the second one is sent again, once.
    {
        let mut ledger = ledger.lock().unwrap();
        ledger.failing.insert("51".into(), "state_unavailable");
        ledger.trades.insert("51".into(), trade("51"));
        ledger.failing.insert("52".into(), "timeout");
    }
    post(51);
    becomes("51", "accepted", "").await;
    post(52);
    becomes("52", "accepted", "").await;
    assert_eq!(opened()[3..], ["51", "52", "52"]);

    // A busy broker gets it again. One whose answer was lost is asked first,
    // and the trade it opened after all is found.
    {
        let mut ledger = ledger.lock().unwrap();
        ledger.failing.insert("45".into(), "busy");
        ledger.failing.insert("46".into(), "timeout");
        ledger.running.insert("46".into());
    }
    post(45);
    becomes("45", "accepted", "").await;
    post(46);
    arrives("46").await;
    post(47);
    becomes("47", "pending", "").await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(opened()[6..], ["45", "45", "46"]);
    hold("47");
    {
        let mut ledger = ledger.lock().unwrap();
        ledger.running.clear();
        ledger.trades.insert("46".into(), trade("46"));
    }
    becomes("46", "accepted", "").await;
    arrives("47").await;
    post(48);
    becomes("48", "pending", "").await;

    // Stopped with an entry on its way and another waiting. The answer and a
    // halt do not wait for the broker.
    let started = std::time::Instant::now();
    let (status, stopped) = call(&app, &token, ("DELETE", "/channels/11"), None).await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["simulation"]["entries_in_flight"], 1);
    assert_eq!(stopped["simulation"]["resting_entries_cancelled"], false);
    assert_eq!(stopped["production"]["resting_entries_cancelled"], true);
    let halt = Some(json!({"flatten": false}));
    assert_eq!(
        call(&app, &token, ("POST", "/halt"), halt).await.0,
        StatusCode::OK
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(approve().await.0, StatusCode::CONFLICT);

    // Every open trade gets a cancel with an id of its own, also the one that
    // opens after the stop.
    let cancels = || -> Vec<Value> {
        let ledger = ledger.lock().unwrap();
        let sent = ledger.sent.iter().filter(|r| r["kind"] == "followup");
        sent.map(|r| r["request"].clone()).collect()
    };
    let targets = || -> BTreeSet<String> {
        let sent = cancels();
        sent.iter()
            .map(|r| r["target_message_id"].as_str().unwrap().to_owned())
            .collect()
    };
    let open = ["36", "41", "42", "43", "45", "46", "51", "52"].map(String::from);
    eventually("the open trades are cancelled", || async {
        (targets() == BTreeSet::from(open.clone())).then_some(())
    })
    .await;
    assert_eq!(approve().await.0, StatusCode::CONFLICT);
    release("47");
    eventually("the late one is cancelled", || async {
        targets().contains("47").then_some(())
    })
    .await;
    becomes("48", "skipped", "stopped").await;
    let sent = cancels();
    let ids: BTreeSet<_> = sent.iter().map(|r| r["message_id"].to_string()).collect();
    assert_eq!((sent.len(), ids.len()), (9, 9));
    for cancel in &sent {
        assert_eq!(cancel["link"], "delete");
        assert_eq!(cancel["actions"], json!(["cancel"]));
    }
    let stops = || async { call(&app, &token, ("GET", "/status"), None).await.1["stops"].clone() };
    eventually("the stop is confirmed", || async {
        (stops().await == json!([])).then_some(())
    })
    .await;
    assert_eq!(approve().await.0, StatusCode::OK);

    // A trade that is gone from the ledger has ended.
    ledger.lock().unwrap().trades.remove("41");
    copier.channels_changed();
    becomes("41", "gone_from_ledger", "").await;

    // The answer is lost, and the ledger was started again after the order left.
    // It may have opened, so it is not sent again and the owner has to look.
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    ledger
        .lock()
        .unwrap()
        .failing
        .insert("53".into(), "timeout");
    ledger.lock().unwrap().since_ms = u64::MAX;
    post(53);
    const LOST: &str = "It is not known whether an entry was opened";
    let told = || {
        let pushes = pushes.lock().unwrap();
        pushes.iter().filter(|text| text.contains(LOST)).count()
    };
    eventually("the owner hears of the lost entry", || async {
        (told() == 1).then_some(())
    })
    .await;
    for _ in 0..3 {
        copier.channels_changed();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert_eq!(told(), 1);
    assert_eq!(opened().iter().filter(|id| *id == "53").count(), 1);
    becomes("53", "outcome_unknown", "").await;
    let (_, stopped) = call(&app, &token, ("DELETE", "/channels/11"), None).await;
    assert_eq!(stopped["simulation"]["entries_in_flight"], 1);
    assert_eq!(approve().await.0, StatusCode::CONFLICT);

    // Nothing was ever sent for production, and no text was stored.
    let sent = ledger.lock().unwrap().sent.clone();
    assert!(sent
        .iter()
        .all(|r| r["request"]["environment"] == "simulation"));
    assert!(!opened().iter().any(|id| id == "48"));
    Ok(())
}
