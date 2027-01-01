//! From a message in the stream to a trade at the broker and back, with the
//! ingest's real server and a fake broker that keeps a ledger.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use jarvis_api::copier::{broker::BrokerClient, config::Config, reader, worker};
use jarvis_identity::surreal::account;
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
    /// Opens that are answered with this error, every time.
    refusing: BTreeMap<String, &'static str>,
    /// The error that every cancel gets, if any.
    no_cancel: Option<&'static str>,
    /// Answer `trade` with the trade of another message.
    mixed_up: bool,
    /// What `status` answers; busy without one.
    status: Option<Value>,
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
                let once = ledger.failing.remove(&id);
                once.or_else(|| ledger.refusing.get(&id).copied())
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
            if let Some(code) = ledger.no_cancel {
                return json!({"error": {"code": code}});
            }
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
            let other = ledger.mixed_up.then(|| trade("99"));
            json!({"ok": {
                "trade": other.as_ref().or(ledger.trades.get(&id)), "ledger_since_ms": ledger.since_ms, "followup_handled": false,
                "running": ledger.held.contains(&id) || ledger.running.contains(&id),
            }})
        }
        "halt" => {
            let state = json!({"halted": true, "flatten_pending": false, "persisted": true});
            json!({"ok": {"simulation": state, "production": state}})
        }
        "status" => match &ledger.lock().unwrap().status {
            Some(status) => json!({"ok": status}),
            None => json!({"error": {"code": "busy"}}),
        },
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

/// Core with an approved channel 11, and everything around it.
struct Rig {
    _dir: tempfile::TempDir,
    db: jarvis_store::Database,
    app: axum::Router,
    token: String,
    signing: SigningKey,
    me: Value,
    /// The approved document.
    document: String,
    copier: Arc<Copier>,
    broker: Arc<BrokerClient>,
    ledger: Shared,
    ingest: Arc<jarvis_signal_ingest::gateway::Shared>,
    notifier: jarvis_api::notify::Notifier,
    pushes: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    async fn new() -> Result<Self, Box<dyn std::error::Error>> {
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
        on.notifier = notifier.clone();
        let app = build_router(on);
        let signing = SigningKey::from_bytes(&rand::random());
        let (token, _) = enroll_login(&app, &signing).await;

        // The approved config has a contract in production too.
        let mut document = config("SXAUTUSDT");
        document["symbols"]["production"] = json!({"XAUUSD": "XAUTUSDT"});
        // A follow-up is the whole message, so this one allows for an entry in
        // the words of another version.
        document["template"]["followups"][0]["pattern"] = "(?:long gold .+, )?sl to entry".into();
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
        let rig = Self {
            _dir: dir,
            db,
            app,
            token,
            signing,
            me,
            document,
            copier,
            broker,
            ledger,
            ingest,
            notifier,
            pushes,
        };
        assert_eq!(rig.approve().await.0, StatusCode::OK);
        // A message counts only when it was surely posted after the approval.
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        Ok(rig)
    }

    async fn approve(&self) -> (StatusCode, Value) {
        self.approve_as(1, &self.document, b"").await
    }

    /// Approve a version, seen while `active` was the active document.
    async fn approve_as(&self, version: u32, document: &str, active: &[u8]) -> (StatusCode, Value) {
        let id = |key: &str| -> Uuid { self.me[key].as_str().unwrap().parse().unwrap() };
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
                version,
                document.as_bytes(),
                hex::encode(sha2::Sha256::digest(active)),
            ),
        };
        let signature = self.signing.sign(&approval.message().unwrap());
        let signed = approval
            .signed_request(&hex::encode(signature.to_bytes()))
            .unwrap();
        self.call(("POST", "/channels/11/approve"), Some(signed))
            .await
    }

    async fn stop(&self) -> (StatusCode, Value) {
        self.call(("DELETE", "/channels/11"), None).await
    }

    async fn call(&self, route: (&str, &str), body: Option<Value>) -> (StatusCode, Value) {
        call(&self.app, &self.token, route, body).await
    }

    /// A paired device with its key and session.
    async fn device(&self) -> (Uuid, SigningKey, String) {
        let key = SigningKey::from_bytes(&rand::random());
        let owner = self.me["user_id"].as_str().unwrap().parse().unwrap();
        let (device, _) = jarvis_identity::register_device(
            &self.db,
            owner,
            "phone",
            jarvis_identity::Platform::Ios,
            "ed25519",
            &key.verifying_key().to_bytes(),
        )
        .await
        .unwrap();
        let challenge = jarvis_identity::create_challenge(&self.db, device.id)
            .await
            .unwrap();
        let proof = jarvis_client_core::login_message(challenge.id, device.id, &challenge.nonce);
        let proof = key.sign(&proof.unwrap()).to_bytes();
        let login = jarvis_identity::login(&self.db, device.id, challenge.id, &proof).await;
        (device.id, key, login.unwrap().token)
    }

    /// The signed request with which a session's device revokes another one.
    async fn revoke(
        &self,
        target: Uuid,
        key: &SigningKey,
        token: &str,
    ) -> axum::response::Response {
        let caller = jarvis_identity::authenticate(&self.db, token)
            .await
            .unwrap();
        let revoke = jarvis_client_core::account::AccountAction::DeviceRevoke;
        let (user, device) = (caller.user.id, caller.device.id);
        let action = account::request_action(&self.db, user, device, revoke, target, None)
            .await
            .unwrap();
        let message = jarvis_client_core::account::account_approval_message(&action).unwrap();
        let path = format!("/v1/auth/account/requests/{}/approve", action.request_id);
        let body = json!({"signature": hex::encode(key.sign(&message).to_bytes())});
        crate::account::request(&self.app, &path, token, body).await
    }

    async fn is_active(&self, device: Uuid) -> bool {
        let owner = self.me["user_id"].as_str().unwrap().parse().unwrap();
        let active = jarvis_identity::list_active_devices(&self.db, owner).await;
        active.unwrap().iter().any(|known| known.id == device)
    }

    async fn active_version(&self) -> Option<u32> {
        store::channels(&self.db).await.unwrap()[0].active_version
    }

    async fn is_audited(&self, line: &str) {
        eventually(line, || async {
            let lines: Vec<String> = self
                .db
                .query("SELECT VALUE event + ' ' + outcome FROM security_audit")
                .await
                .unwrap()
                .check()
                .unwrap()
                .take_serde(0)
                .unwrap();
            lines.iter().any(|known| known == line).then_some(())
        })
        .await
    }

    fn start(&self, limits: worker::Limits) -> tokio::task::JoinHandle<()> {
        let (copier, broker) = (self.copier.clone(), self.broker.clone());
        worker::start(
            self.db.clone(),
            copier,
            broker,
            self.notifier.clone(),
            limits,
        );
        reader::start(self.db.clone(), self.copier.clone())
    }

    /// A follow-up's target, link, version, result and reason.
    async fn followup(&self, id: &str) -> Option<String> {
        let rows: Vec<Value> = self
            .db
            .query(
                "SELECT target_message_id, link, config_version, actions, result, reason \
                 FROM copier_followups WHERE record::id(id) = $id",
            )
            .bind_vars(json!({"id": format!("simulation:{id}")}))
            .await
            .unwrap()
            .check()
            .unwrap()
            .take_serde(0)
            .unwrap();
        let row = rows.into_iter().next()?;
        let text = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
        assert_eq!(text("actions"), r#"["move_sl_to_entry"]"#);
        let text = format!(
            "{} {} v{} {} {}",
            text("target_message_id"),
            text("link"),
            row["config_version"],
            text("result"),
            text("reason")
        );
        Some(text.trim_end().to_owned())
    }

    async fn followup_is(&self, id: String, expected: &str) {
        eventually(&format!("{id} is {expected}"), || async {
            (self.followup(&id).await? == expected).then_some(())
        })
        .await
    }

    fn post(&self, id: u64) {
        let (kind, message) = (EventKind::Create, message(id));
        self.ingest.hub.publish(kind, false, message);
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap()
    }

    async fn row(&self, id: &str) -> Option<(String, String)> {
        let message = id.split('-').next().unwrap_or(id).to_owned();
        let rows = store::dispatches(&self.db, &[message]).await.unwrap();
        let row = rows
            .into_iter()
            .find(|r| r.id == format!("simulation:{id}"));
        row.map(|row| (row.result, row.reason.unwrap_or_default()))
    }

    async fn becomes(&self, id: &str, result: &str, reason: &str) {
        eventually(&format!("{id} is {result} {reason}"), || async {
            (self.row(id).await? == (result.to_owned(), reason.to_owned())).then_some(())
        })
        .await
    }

    /// The message ids of the orders, in order of arrival.
    fn opened(&self) -> Vec<String> {
        let ledger = self.ledger();
        let sent = ledger.sent.iter().filter(|r| r["kind"] == "open");
        sent.map(|r| r["request"]["message_id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// How many pushes had this text.
    fn told(&self, text: &str) -> usize {
        let pushes = self.pushes.lock().unwrap();
        pushes.iter().filter(|push| push.contains(text)).count()
    }

    async fn is_told(&self, text: &str) {
        eventually(text, || async { (self.told(text) > 0).then_some(()) }).await
    }
}

fn snowflake(id: u64) -> Snowflake {
    Snowflake::try_from(id.to_string()).unwrap()
}

/// An entry posted now.
fn message(id: u64) -> Message {
    Message {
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
    }
}

const LATER: worker::Limits = worker::Limits {
    unconfirmed: std::time::Duration::from_secs(120),
    silence: std::time::Duration::from_secs(300),
    compare: std::time::Duration::from_secs(60),
};

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn entries_are_sent_once_and_a_stop_cancels_what_rests(
) -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    let (db, app, token) = (&rig.db, &rig.app, &rig.token);
    let (ingest, copier, ledger) = (&rig.ingest, &rig.copier, &rig.ledger);
    let approve = || rig.approve();
    let post = |id: u64| rig.post(id);
    let delete = |id: u64| ingest.hub.publish(EventKind::Delete, false, message(id));
    let row = |id: &'static str| rig.row(id);
    let becomes = |id: &'static str, result: &'static str, reason: &'static str| {
        rig.becomes(id, result, reason)
    };
    let opened = || rig.opened();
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
        config_version: 1,
        intent: serde_json::from_value(json!({
            "instrument": "XAUUSD", "side": "buy", "entry": "market", "sl": "2400", "tps": ["2500"],
        }))?,
        edited_at: None,
    };
    assert!(store::add_entry(db, &sent_before).await?);
    assert!(store::mark_sent(db, &sent_before.id, OffsetDateTime::now_utc()).await?);
    let resting = trade("36");
    ledger.lock().unwrap().trades.insert("36".into(), resting);
    rig.start(LATER);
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
    let (status, stopped) = call(app, token, ("DELETE", "/channels/11"), None).await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["simulation"]["entries_in_flight"], 1);
    assert_eq!(stopped["simulation"]["resting_entries_cancelled"], false);
    assert_eq!(stopped["production"]["resting_entries_cancelled"], true);
    let halt = Some(json!({"flatten": false}));
    assert_eq!(
        call(app, token, ("POST", "/halt"), halt).await.0,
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
    let stops = || async { call(app, token, ("GET", "/status"), None).await.1["stops"].clone() };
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
    const LOST: &str = "It is not known whether one or more entries were opened";
    let told = || rig.told(LOST);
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
    let (_, stopped) = call(app, token, ("DELETE", "/channels/11"), None).await;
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

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn the_owner_hears_what_is_not_confirmed() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    let seconds = std::time::Duration::from_secs;
    // A mandate and a trade in production, which Core never sends to.
    let account = |halted: bool, trades: Value| {
        let mut account = super::broker::environment(true);
        account["strategies"][0]["environment"] = "production".into();
        account["halted"] = halted.into();
        account["trades"] = trades;
        account
    };
    let status = |halted: bool| {
        json!({
            "version": "1", "live_enabled": true, "issues": [],
            "simulation": account(false, json!([])),
            "production": account(halted, json!([trade("71")])),
        })
    };
    rig.ledger().status = Some(status(false));
    rig.start(worker::Limits {
        unconfirmed: seconds(2),
        silence: seconds(4),
        compare: std::time::Duration::ZERO,
    });
    const UNKNOWN: &str = "trades that Jarvis does not know";
    const HALT: &str = "The copier was halted, but it is not confirmed";
    const STOP: &str = "A channel was stopped, but it is not confirmed";
    const SILENT: &str = "The copier broker has not answered";
    rig.is_told(UNKNOWN).await;

    // One that stays busy does not hold up the next.
    rig.ledger()
        .refusing
        .insert("61".into(), "exchange_unavailable");
    rig.post(61);
    rig.post(62);
    rig.becomes("62", "accepted", "").await;
    assert_ne!(rig.row("61").await.ok_or("no row")?.0, "accepted");
    rig.ledger().refusing.clear();
    rig.becomes("61", "accepted", "").await;

    // Halted, and an entry order still waits.
    assert_eq!(rig.told(HALT), 0);
    rig.ledger().status = Some(status(true));
    let round = || rig.copier.channels_changed();
    for _ in 0..4 {
        round();
        tokio::time::sleep(seconds(1)).await;
    }
    round();
    rig.is_told(HALT).await;

    // An answer about another trade is no answer, and nothing is stored.
    rig.ledger().mixed_up = true;
    for _ in 0..6 {
        round();
        tokio::time::sleep(seconds(1)).await;
    }
    rig.is_told(SILENT).await;
    let rows = store::dispatches(&rig.db, &["61".into(), "62".into()]).await?;
    for row in &rows {
        let stored: Value = serde_json::from_str(row.trade.as_deref().ok_or("no trade")?)?;
        assert_eq!(stored["message_id"], row.message_id.as_str());
    }
    rig.ledger().mixed_up = false;

    // The broker refuses the cancels. Each is tried with the same id, the
    // owner hears it once, and the channel cannot be approved again.
    rig.ledger().no_cancel = Some("busy");
    assert_eq!(rig.stop().await.0, StatusCode::OK);
    rig.is_told(STOP).await;
    assert_eq!(rig.approve().await.0, StatusCode::CONFLICT);
    let ids = |rig: &Rig| {
        let ledger = rig.ledger();
        let sent = ledger.sent.iter().filter(|r| r["kind"] == "followup");
        sent.map(|r| r["request"]["message_id"].to_string())
            .collect::<Vec<_>>()
    };
    round();
    eventually("a cancel is tried again", || async {
        (ids(&rig).len() > 2).then_some(())
    })
    .await;
    assert_eq!(ids(&rig).into_iter().collect::<BTreeSet<_>>().len(), 2);
    rig.ledger().no_cancel = None;
    round();
    eventually("the stop is confirmed", || async {
        round();
        (rig.call(("GET", "/status"), None).await.1["stops"] == json!([])).then_some(())
    })
    .await;
    for text in [UNKNOWN, HALT, STOP, SILENT] {
        assert_eq!(rig.told(text), 1, "{text}");
    }
    assert!(rig
        .ledger()
        .sent
        .iter()
        .all(|r| r["request"]["environment"] == "simulation"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_stop_and_a_revocation_confirm_only_what_is_true(
) -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    let gate = &rig.copier.gate;
    let seconds = std::time::Duration::from_secs;
    let active = || rig.active_version();

    // Stopped behind an approval that takes too long: not confirmed, and what
    // the approval does afterwards does not undo it.
    let stops = gate.stops_of("11");
    let approving = gate.enter().await;
    assert_eq!(rig.stop().await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!gate.allow("11", stops));
    drop(approving);
    assert_eq!(active().await, None);
    rig.start(LATER);
    assert!(gate.is_stopped("11"));
    assert_eq!(rig.approve().await.0, StatusCode::OK);
    assert!(!gate.is_stopped("11"));

    // An approval that waited while the channel was stopped.
    let held = gate.enter().await;
    let (approved, stopped, ()) = tokio::join!(
        rig.approve(),
        async {
            tokio::time::sleep(seconds(2)).await;
            rig.stop().await
        },
        async {
            tokio::time::sleep(seconds(4)).await;
            drop(held);
        }
    );
    assert_eq!(approved.0, StatusCode::CONFLICT, "{}", approved.1);
    assert_eq!(approved.1["code"], Value::Null);
    assert_eq!(stopped.0, StatusCode::OK);
    assert_eq!(active().await, None);

    // The stop cannot be written: the channel is active in the database, but
    // its entries do not leave.
    assert_eq!(rig.approve().await.0, StatusCode::OK);
    tokio::time::sleep(seconds(6)).await;
    rig.db
        .query(
            "DEFINE EVENT refuse ON copier_channels WHEN $after.active_version = NONE \
             THEN { THROW 'refused' }",
        )
        .await?
        .check()?;
    assert_eq!(rig.stop().await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(active().await, Some(1));
    rig.post(81);
    rig.becomes("81", "skipped", "stopped").await;
    assert_eq!(rig.opened(), Vec::<String>::new());

    // A device is revoked while an entry is leaving. It is done either way,
    // and confirmed only when that entry is gone.
    for settles in [true, false] {
        let (device, _, _) = rig.device().await;
        let leaving = gate.enter().await;
        let (answer, ()) = tokio::join!(rig.revoke(device, &rig.signing, &rig.token), async {
            // Done after 10 s, while the entry is still leaving.
            tokio::time::sleep(seconds(13)).await;
            assert!(!rig.is_active(device).await);
            if !settles {
                tokio::time::sleep(seconds(10)).await;
            }
            drop(leaving);
        });
        // The apps take anything else for "not revoked".
        assert_eq!(answer.status(), StatusCode::OK);
        let answer = json_body(answer).await;
        assert_eq!(answer["status"], "completed");
        let warning = answer["warning"].as_str();
        assert_eq!(warning.is_none(), settles, "{warning:?}");
        const REVOKED: &str = "A device was revoked, but one copied trade";
        if settles {
            assert_eq!(rig.told(REVOKED), 0);
        } else {
            rig.is_told(REVOKED).await;
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_revocation_waits_for_the_entry_that_is_leaving() -> Result<(), Box<dyn std::error::Error>>
{
    use futures_util::FutureExt;
    let rig = Rig::new().await?;
    rig.start(LATER);
    rig.post(90);
    rig.becomes("90", "accepted", "").await;

    // The last write before an entry leaves is slow, so the revocation of the
    // device that approved the config arrives in the middle of it.
    rig.db
        .query(
            "DEFINE EVENT slow ON copier_dispatches WHEN $before.result = 'pending' \
             AND $after.result = 'outcome_unknown' THEN { sleep(600ms) }",
        )
        .await?
        .check()?;
    let (_, key, token) = rig.device().await;
    let approver: Uuid = rig.me["device_id"].as_str().ok_or("device")?.parse()?;
    rig.post(91);
    eventually("the entry is leaving", || async {
        let free = rig.copier.gate.enter().now_or_never();
        free.is_none().then_some(())
    })
    .await;
    let answer = rig.revoke(approver, &key, &token).await;
    assert_eq!(answer.status(), StatusCode::OK);
    assert_eq!(json_body(answer).await, json!({"status": "completed"}));
    assert!(!rig.is_active(approver).await);

    // It left before the confirmation, and nothing does after it.
    eventually("the entry has left", || async {
        (rig.opened().len() > 1).then_some(())
    })
    .await;
    rig.post(92);
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    assert_eq!(rig.opened(), ["90", "91"]);
    Ok(())
}

/// The apps give up after 15 s, and a closed connection drops the request.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn what_the_owner_asked_goes_on_without_the_app() -> Result<(), Box<dyn std::error::Error>> {
    async fn hang_up<T>(asked: impl std::future::Future<Output = T>) {
        let second = std::time::Duration::from_secs(1);
        assert!(tokio::time::timeout(second, asked).await.is_err());
    }
    let rig = Rig::new().await?;
    let gate = &rig.copier.gate;

    let (device, _, _) = rig.device().await;
    let held = gate.enter().await;
    hang_up(rig.revoke(device, &rig.signing, &rig.token)).await;
    assert!(rig.is_active(device).await);
    drop(held);
    let revoked = jarvis_client_core::account::AccountAction::DeviceRevoke.as_str();
    rig.is_audited(&format!("{revoked} ok")).await;
    assert!(!rig.is_active(device).await);

    let held = gate.enter().await;
    hang_up(rig.stop()).await;
    drop(held);
    rig.is_audited("copier.channel.deactivate inactive").await;
    assert_eq!(rig.active_version().await, None);

    let held = gate.enter().await;
    hang_up(rig.approve()).await;
    drop(held);
    eventually("the approval is stored", || async {
        rig.active_version().await
    })
    .await;
    assert!(!gate.is_stopped("11"));

    // Both, and the stop was later: it holds, also in the database.
    assert_eq!(rig.stop().await.0, StatusCode::OK);
    let held = gate.enter().await;
    hang_up(rig.approve()).await;
    hang_up(rig.stop()).await;
    drop(held);
    rig.is_audited("copier.config.approve stopped_meanwhile")
        .await;
    eventually("the stop is stored", || async {
        rig.active_version().await.is_none().then_some(())
    })
    .await;
    assert!(gate.is_stopped("11"));

    // A halt is followed at once, also when the broker says nothing more and
    // Core has no trade.
    rig.start(worker::Limits {
        unconfirmed: std::time::Duration::from_secs(2),
        ..LATER
    });
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let halt = Some(json!({"flatten": false}));
    assert_eq!(rig.call(("POST", "/halt"), halt).await.0, StatusCode::OK);
    rig.is_told("The copier was halted, but it is not confirmed")
        .await;
    Ok(())
}

/// Every follow-up gets a row that says what has to be sent or why not, and
/// none of it reaches the broker.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn follow_ups_are_recorded_and_not_sent() -> Result<(), Box<dyn std::error::Error>> {
    const MOVE: &str = "sl to entry";
    let rig = Rig::new().await?;
    let seconds = std::time::Duration::from_secs;
    rig.start(LATER);
    // Adding the channel is a gap that ends later than the call can take.
    tokio::time::sleep(seconds(17)).await;
    let publish = |kind, backfilled, message| rig.ingest.hub.publish(kind, backfilled, message);
    let says = |id: u64, text: &str, reply_to: Option<u64>| Message {
        content: Some(text.into()),
        reply_to: reply_to.map(snowflake),
        ..message(id)
    };
    let edit = |id: u64, text: &str, reply_to: Option<u64>| {
        // The ingest drops a second edit with the same time.
        let at = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        let message = Message {
            edited_at_ms: Some(at),
            ..says(id, text, reply_to)
        };
        publish(EventKind::Update, false, message);
        format!("{id}-e{at}")
    };
    let post = |id, text: &str, reply_to| {
        publish(EventKind::Create, false, says(id, text, reply_to));
    };
    let row = |id: String| {
        let rig = &rig;
        async move { rig.followup(&id).await }
    };
    let is = |id: &str, expected: &'static str| rig.followup_is(id.to_owned(), expected);

    rig.post(101);
    rig.becomes("101", "accepted", "").await;
    // The posts here have whole seconds.
    tokio::time::sleep(seconds(1)).await;
    post(102, MOVE, None);
    is("102", "101 last_signal v1 pending").await;
    post(103, MOVE, Some(102));
    is("103", "101 reply v1 pending").await;
    // Too old, or fetched later: kept, and not for sending.
    let old = OffsetDateTime::now_utc() - Duration::seconds(700);
    let old = Message {
        created_at_ms: old.unix_timestamp() * 1000,
        ..says(104, MOVE, Some(101))
    };
    publish(EventKind::Create, false, old);
    is("104", "101 reply v1 skipped late").await;
    publish(EventKind::Create, true, says(105, MOVE, Some(101)));
    is("105", "101 reply v1 skipped late").await;
    // Nobody else has a say.
    let stranger = Message {
        author_id: Some(snowflake(99)),
        ..says(106, MOVE, Some(101))
    };
    publish(EventKind::Create, false, stranger);

    // Changed before it was sent. Chatter can become one too.
    let edited = edit(103, MOVE, Some(102));
    is(&edited, "101 reply v1 pending").await;
    is("103", "101 reply v1 skipped superseded").await;
    edit(103, "never mind", Some(102));
    is(&edited, "101 reply v1 skipped superseded").await;
    publish(EventKind::Delete, false, message(102));
    is("102", "101 last_signal v1 skipped deleted").await;
    post(107, "good morning", None);
    let edited = edit(107, MOVE, None);
    is(&edited, "101 last_signal v1 pending").await;

    // An entry that did not leave is given up, and was never a trade. One that
    // is edited into a follow-up is not about the trade before it.
    rig.ledger().refusing.insert("110".into(), "busy");
    rig.post(110);
    eventually("110 waits", || rig.row("110")).await;
    tokio::time::sleep(seconds(1)).await;
    post(111, MOVE, None);
    is("111", "110 last_signal v1 pending").await;
    rig.becomes("110", "skipped", "followed_up").await;
    post(112, MOVE, Some(110));
    is("112", "110 reply v1 skipped target_not_traded").await;
    let changed = edit(101, MOVE, None);
    // Without a target there is no row either.
    post(113, MOVE, Some(99));
    post(114, MOVE, Some(101));
    is("114", "101 reply v1 pending").await;
    for id in ["106", &changed, "113"] {
        assert_eq!(row(id.to_owned()).await, None, "{id}");
    }
    let none = store::signal(&rig.db, "113").await?.ok_or("no signal")?;
    assert_eq!(none.signal.reason.as_deref(), Some("reply_not_a_signal"));
    let entry = store::signal(&rig.db, "101").await?.ok_or("no signal")?;
    assert_eq!(entry.edit_reason.as_deref(), Some("edited_entry"));

    // Version 2 has other words for everything. The trade is still that of
    // version 1, and what is an entry for one and a follow-up for the other is
    // neither.
    let mut document: Value = serde_json::from_str(&rig.document)?;
    document["template"]["entry_patterns"] =
        json!(["(?P<side>long) (?P<instrument>gold) sl (?P<sl>[0-9.]+) tp (?P<tp1>[0-9.]+)"]);
    document["template"]["side_words"]["buy"] = json!(["long"]);
    document["template"]["followups"][0]["pattern"] = "break even".into();
    let document = Config::parse(&document.to_string())?.canonical()?;
    let draft = store::Draft {
        channel_id: "11".into(),
        guild_id: "1".into(),
        name: "signals".into(),
        parent_version: Some(1),
        author: store::Author::Owner,
        config: document.clone(),
        changed_by: "test".into(),
    };
    assert_eq!(store::insert_version(&rig.db, &draft).await?, 2);
    let active = rig.document.as_bytes();
    let approved = rig.approve_as(2, &document, active).await;
    assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
    tokio::time::sleep(seconds(6)).await;
    const LONG: &str = "long gold sl 2400 tp 2500";
    post(120, MOVE, Some(101));
    is("120", "101 reply v1 pending").await;
    post(121, "break even", Some(101));
    is("121", "101 reply v2 skipped not_read_by_trade").await;
    post(122, &format!("{LONG}, {MOVE}"), Some(101));
    is("122", "101 reply v1 skipped versions_disagree").await;
    post(123, LONG, None);
    rig.becomes("123", "accepted", "").await;
    assert_eq!(rig.row("122").await, None);
    assert_eq!(rig.opened().last().map(String::as_str), Some("123"));
    assert!(rig.ledger().sent.iter().all(|r| r["kind"] == "open"));

    // Stopped: still read for the trades that are open, and no entry leaves.
    assert_eq!(rig.stop().await.0, StatusCode::OK);
    let followed = || rig.ingest.channels.borrow().len();
    post(130, LONG, None);
    post(131, MOVE, Some(101));
    is("131", "101 reply v1 pending").await;
    post(132, "break even", Some(123));
    is("132", "123 reply v2 pending").await;
    assert_eq!(followed(), 1);
    assert_eq!(rig.row("130").await, None);
    assert!(store::signal(&rig.db, "130").await?.is_some());

    // The device that approved both versions is revoked: nothing is read.
    let (_, key, token) = rig.device().await;
    let approver: Uuid = rig.me["device_id"].as_str().ok_or("device")?.parse()?;
    let revoked = rig.revoke(approver, &key, &token).await;
    assert_eq!(revoked.status(), StatusCode::OK);
    post(133, MOVE, Some(101));
    tokio::time::sleep(seconds(2)).await;
    assert_eq!(row("133".into()).await, None);
    assert_eq!(store::signal(&rig.db, "133").await?, None);

    // The channel is followed until its last trade has ended.
    for trade in rig.ledger().trades.values_mut() {
        trade["phase"] = "closed".into();
    }
    eventually("the channel is not followed any more", || async {
        rig.copier.channels_changed();
        (followed() == 0).then_some(())
    })
    .await;

    // All the broker ever got are the entries and the cancels after the stop.
    let sent = rig.ledger().sent.clone();
    for request in sent.iter().filter(|r| r["kind"] != "open") {
        assert_eq!(request["request"]["link"], "delete", "{request}");
        assert_eq!(request["request"]["actions"], json!(["cancel"]));
    }
    Ok(())
}

/// What was linked before a gap stays linked, and a live copy counts after the
/// one that was fetched.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_waiting_follow_up_survives_what_is_missed() -> Result<(), Box<dyn std::error::Error>> {
    const MOVE: &str = "sl to entry";
    let seconds = std::time::Duration::from_secs;
    let rig = Rig::new().await?;
    let reading = rig.start(LATER);
    tokio::time::sleep(seconds(17)).await;
    let says = |id: u64, text: &str, edited_at_ms: Option<i64>| Message {
        content: Some(text.into()),
        edited_at_ms,
        ..message(id)
    };
    let hub = &rig.ingest.hub;
    let is = |id: &str, expected: &'static str| rig.followup_is(id.to_owned(), expected);
    const WAITS: &str = "101 last_signal v1 pending";

    rig.post(101);
    rig.becomes("101", "accepted", "").await;
    tokio::time::sleep(seconds(1)).await;
    let close = says(102, MOVE, None);
    hub.publish(EventKind::Create, true, close.clone());
    is("102", "101 last_signal v1 skipped late").await;
    hub.publish(EventKind::Create, false, close);
    is("102", WAITS).await;

    // Fetched after an edit: of what comes live after that only the edit waits.
    let at = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
    let (first, edited) = (says(103, MOVE, None), says(103, MOVE, Some(at)));
    let id = format!("103-e{at}");
    hub.publish(EventKind::Create, true, edited.clone());
    is(&id, "101 last_signal v1 skipped late").await;
    hub.publish(EventKind::Create, false, first);
    is("103", "101 last_signal v1 skipped superseded").await;
    hub.publish(EventKind::Update, false, edited);
    is(&id, WAITS).await;
    is("103", "101 last_signal v1 skipped superseded").await;

    // A gap, and then a new approval. An edit still finds the same trade.
    let edit = |text: &str| {
        let at = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        let edited = says(102, text, Some(at));
        hub.publish(EventKind::Update, false, edited.clone());
        (format!("102-e{at}"), edited)
    };
    let missed = jarvis_signal_ingest::GapReason::Undecodable;
    hub.gap(missed, snowflake(11));
    let (first, _) = edit(MOVE);
    is(&first, WAITS).await;
    is("102", "101 last_signal v1 skipped superseded").await;
    let document = rig.document.as_str();
    let approved = rig.approve_as(1, document, document.as_bytes()).await;
    assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
    let (second, edited) = edit(MOVE);
    is(&second, WAITS).await;
    is(&first, "101 last_signal v1 skipped superseded").await;

    // The ingest starts again and fetches the message once more.
    reading.abort();
    let dir = tempfile::tempdir()?;
    let (ingest, copier) = real_ingest(dir.path());
    let hub = &ingest.hub;
    hub.publish(EventKind::Create, true, edited.clone());
    reader::start(rig.db.clone(), Arc::new(copier));
    let handled = |seq: u64| {
        let (db, instance) = (&rig.db, hub.instance_id);
        async move {
            eventually(&format!("seq {seq} is handled"), || async {
                let cursor = store::cursor(db).await.unwrap()?;
                ((cursor.instance_id, cursor.seq) == (instance, seq)).then_some(())
            })
            .await
        }
    };
    handled(1).await;
    is(&second, WAITS).await;

    // Only other words end it.
    hub.publish(
        EventKind::Update,
        false,
        Message {
            content: Some("never mind".into()),
            edited_at_ms: edited.edited_at_ms.map(|at| at + 1),
            ..edited
        },
    );
    handled(2).await;
    is(&second, "101 last_signal v1 skipped superseded").await;
    assert!(rig.ledger().sent.iter().all(|r| r["kind"] == "open"));
    Ok(())
}

/// The first text of a message can come after its edit: when that was fetched
/// first, or when both are live. It is never sent then.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn an_entry_is_sent_with_its_latest_text() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(LATER);
    let publish = |kind, backfilled, message| rig.ingest.hub.publish(kind, backfilled, message);
    let at = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
    let edit = |id: u64, text: &str| Message {
        content: Some(text.into()),
        edited_at_ms: Some(at),
        ..message(id)
    };
    const NEWER: &str = "buy gold sl 2410 tp 2500";
    // The stop-losses that were sent for a message.
    let stops = |id: &str| -> Vec<String> {
        let ledger = rig.ledger();
        let opens = ledger.sent.iter().filter(|r| r["kind"] == "open");
        opens
            .map(|r| &r["request"])
            .filter(|r| r["message_id"] == id)
            .map(|r| r["intent"]["sl"].as_str().unwrap_or_default().to_owned())
            .collect()
    };

    rig.post(200);
    rig.becomes("200", "accepted", "").await;
    // Fetched with its edit, and then all of it live.
    publish(EventKind::Create, true, edit(201, NEWER));
    rig.post(201);
    publish(EventKind::Update, false, edit(201, NEWER));
    // The same, edited into something that is no entry.
    for (id, text) in [(202, "never mind"), (203, "cancelled")] {
        publish(EventKind::Create, true, edit(id, text));
        rig.post(id);
        publish(EventKind::Update, false, edit(id, text));
    }
    // Live, in the wrong order, and in the right one.
    publish(EventKind::Update, false, edit(204, NEWER));
    rig.post(204);
    rig.post(205);
    rig.becomes("205", "accepted", "").await;
    publish(EventKind::Update, false, edit(205, NEWER));
    rig.post(206);
    rig.becomes("206", "accepted", "").await;

    for id in ["201", "204"] {
        rig.becomes(&format!("{id}-e{at}"), "accepted", "").await;
        assert_eq!(stops(id), ["2410"], "{id}");
        assert_eq!(rig.row(id).await, None, "{id}");
    }
    for id in ["202", "203"] {
        assert_eq!(stops(id), Vec::<String>::new(), "{id}");
        assert_eq!(rig.row(id).await, None, "{id}");
    }
    for id in ["205", "206"] {
        assert_eq!(stops(id), ["2400"], "{id}");
    }
    Ok(())
}
