//! From a message in the stream to a trade at the broker and back, with the
//! ingest's real server and a fake broker that keeps a ledger.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use jarvis_api::copier::{broker::BrokerClient, config::Config, reader, worker};
use jarvis_client_core::copier::{CopierApproval, CopierOperation};
use jarvis_identity::surreal::account;
use jarvis_signal_ingest::{EventKind, Message, Snowflake};
use jarvis_signal_template::Action;
use time::Duration;

use super::*;

mod e2e;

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
    /// Follow-ups that were carried out.
    handled: BTreeSet<String>,
    /// Follow-ups that are carried out but answered with a timeout.
    lost: BTreeSet<String>,
    /// What is left out of a follow-up.
    left_out: BTreeMap<String, Value>,
    /// The error that every follow-up and cancel gets, if any.
    no_cancel: Option<&'static str>,
    /// Trades that are asked for and answered with this error.
    hidden: BTreeMap<String, &'static str>,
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

fn minutes_ago(minutes: i64) -> Value {
    let at = OffsetDateTime::now_utc() - time::Duration::minutes(minutes);
    json!(at.unix_timestamp_nanos() / 1_000_000)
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
            let request = &request["request"];
            let own = id(request);
            {
                let mut ledger = ledger.lock().unwrap();
                ledger
                    .sent
                    .push(json!({"kind": "followup", "request": request}));
                let once = ledger.failing.remove(&own);
                let code = ledger.no_cancel.or(once);
                if let Some(code) = code.or_else(|| ledger.refusing.get(&own).copied()) {
                    return json!({"error": {"code": code}});
                }
            }
            while ledger.lock().unwrap().held.contains(&own) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let mut ledger = ledger.lock().unwrap();
            // An edit of an entry is one change of it.
            let own_change = request["link"] == "edit";
            let base = |id: &str| match own_change {
                true => id.to_owned(),
                false => id.split("-e").next().unwrap_or_default().to_owned(),
            };
            if ledger.handled.iter().any(|id| base(id) == base(&own)) {
                return json!({"ok": {"result": "duplicate"}});
            }
            let open = |trade: &Value| trade["phase"] == "open";
            let alone = ledger.trades.values().filter(|trade| open(trade)).count() == 1;
            let target = request["target_message_id"].as_str().unwrap_or_default();
            let Some(trade) = ledger.trades.get_mut(target).filter(|trade| open(trade)) else {
                return json!({"ok": {"result": "no_open_trade"}});
            };
            if request["link"] == "last_signal" && !alone {
                return json!({"ok": {"result": "not_unique"}});
            }
            trade["entries_resting"] = false.into();
            if request["actions"] == json!(["close_all"]) && trade["issue"].is_null() {
                trade["phase"] = "closed".into();
            }
            let trade = trade.clone();
            ledger.handled.insert(own.clone());
            if ledger.lost.remove(&own) {
                return json!({"error": {"code": "timeout"}});
            }
            let skipped = ledger.left_out.get(&own).cloned().unwrap_or(json!([]));
            json!({"ok": {"result": "applied", "trade": trade, "skipped": skipped}})
        }
        "trade" => {
            let (ledger, id) = (ledger.lock().unwrap(), id(&request));
            if let Some(code) = ledger.hidden.get(&id) {
                return json!({"error": {"code": code}});
            }
            let asked = request["followup_id"].as_str().unwrap_or_default();
            let handled = ledger.handled.contains(asked);
            let other = ledger.mixed_up.then(|| trade("99"));
            let mut trade = other.or(ledger.trades.get(&id).cloned());
            // Just read, unless the test says something else.
            for time in ["stop_confirmed_at_ms", "read_at_ms"] {
                if let Some(trade) = trade.as_mut().filter(|trade| trade.get(time).is_none()) {
                    trade[time] = minutes_ago(0);
                }
            }
            json!({"ok": {
                "trade": trade, "ledger_since_ms": ledger.since_ms, "followup_handled": handled,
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
        let dir = tempfile::tempdir()?;
        let (broker, ledger) = ledger_broker(dir.path());
        let rig = Self::with(dir, broker, ledger, config("SXAUTUSDT")).await?;
        rig.follow_channel().await;
        Ok(rig)
    }

    /// Core with a broker, and a channel with a draft of this config.
    async fn with(
        dir: tempfile::TempDir,
        broker: BrokerClient,
        ledger: Shared,
        mut document: Value,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
        db.signin(Root {
            username: env::var("JARVIS_SURREAL_TEST_USER")?,
            password: env::var("JARVIS_SURREAL_TEST_PASS")?,
        })
        .await?;
        let ns = format!("copier_worker_{}", Uuid::now_v7().simple());
        jarvis_store::testing::use_scratch(&db, ns, "core").await?;
        jarvis_store::apply_baseline_schema(&db).await?;
        let (ingest, copier) = real_ingest(dir.path());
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
        document["symbols"]["production"] = json!({"XAUUSD": "XAUTUSDT"});
        // A follow-up is the whole message, so this one allows for an entry in
        // the words of another version.
        document["template"]["followups"][0]["pattern"] = "(?:long gold .+, )?sl to entry".into();
        let more = json!([
            {"actions": ["update_sl"], "pattern": "sl (?P<sl>[0-9.]+)"},
            {"actions": ["close_partial"], "pattern": "close (?P<percent>[0-9]+)%"},
            {"actions": ["close_all"], "pattern": "close all"},
            {"actions": ["cancel"], "pattern": "cancel"},
            {"actions": ["tp1_hit"], "pattern": "tp1 hit"},
            {"actions": ["trim_some"], "pattern": "trim some"},
        ]);
        let followups = document["template"]["followups"].as_array_mut().unwrap();
        followups.extend(more.as_array().unwrap().clone());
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
        Ok(Self {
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
        })
    }

    /// Approve the draft.
    async fn follow_channel(&self) {
        assert_eq!(self.approve().await.0, StatusCode::OK);
        // A message counts only when it was surely posted after the approval.
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    }

    async fn approve(&self) -> (StatusCode, Value) {
        self.approve_as(1, &self.document, b"").await
    }

    /// Approve a version, seen while `active` was the active document.
    async fn approve_as(&self, version: u32, document: &str, active: &[u8]) -> (StatusCode, Value) {
        let signed = self.signed(ConfigOperation::new(
            "11".into(),
            version,
            document.as_bytes(),
            hex::encode(sha2::Sha256::digest(active)),
        ));
        self.call(("POST", "/channels/11/approve"), Some(signed))
            .await
    }

    /// An operation as the owner's device approves it.
    fn signed<O: CopierOperation>(&self, operation: O) -> Value {
        let id = |key: &str| -> Uuid { self.me[key].as_str().unwrap().parse().unwrap() };
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let approval = CopierApproval {
            request_id: Uuid::now_v7(),
            nonce_hex: hex::encode(rand::random::<[u8; 32]>()),
            user_id: id("user_id"),
            device_id: id("device_id"),
            issued_at: now,
            expires_at: now + 120,
            operation,
        };
        let signature = self.signing.sign(&approval.message().unwrap());
        approval
            .signed_request(&hex::encode(signature.to_bytes()))
            .unwrap()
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
                "SELECT target_message_id, link, config_version, result, reason \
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
        let text = format!(
            "{} {} v{} {} {}",
            text("target_message_id"),
            text("link"),
            row["config_version"],
            text("result"),
            text("reason")
        );
        Some(text.trim().to_owned())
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

    /// Nothing is left to tell of this follow-up.
    async fn is_told_all(&self, id: &str) {
        eventually(&format!("all of {id} is told"), || async {
            let untold = store::untold_followups(&self.db).await.ok()?;
            let is_left = untold.iter().any(|row| row.request.message_id == id);
            (!is_left).then_some(())
        })
        .await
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
    unread: std::time::Duration::from_secs(120),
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
        ..LATER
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
    let unconfirmed = || async {
        let get = |path| call(&rig.app, &rig.token, ("GET", path), None);
        let (list, detail) = (get("/channels").await.1, get("/channels/11").await.1);
        let listed = list["channels"][0]["stop_unconfirmed"].clone();
        assert_eq!(listed, detail["channel"]["stop_unconfirmed"]);
        listed
    };
    assert_eq!(unconfirmed().await, false);
    assert_eq!(rig.stop().await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(active().await, Some(1));
    assert_eq!(unconfirmed().await, true);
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

/// Every follow-up gets a row that says what has to be sent or why not.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn follow_ups_are_recorded_with_what_they_are_about() -> Result<(), Box<dyn std::error::Error>>
{
    const MOVE: &str = "sl to entry";
    let rig = Rig::new().await?;
    // So what has to be sent keeps waiting.
    rig.ledger().no_cancel = Some("busy");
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
    is("111", "110 last_signal v1 skipped target_not_traded").await;
    rig.becomes("110", "skipped", "followed_up").await;
    post(112, MOVE, Some(110));
    is("112", "110 reply v1 skipped target_not_traded").await;
    let changed = edit(101, MOVE, None);
    // Without a target there is only the reason.
    post(113, MOVE, Some(99));
    post(114, MOVE, Some(101));
    is("114", "101 reply v1 pending").await;
    assert_eq!(row("106".into()).await, None);
    is(&changed, "101 edit v1 skipped edited_entry").await;
    is("113", "reply v1 skipped reply_not_a_signal").await;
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

    // The device that approved both versions is revoked: still read for the
    // trades that are open.
    let (_, key, token) = rig.device().await;
    let approver: Uuid = rig.me["device_id"].as_str().ok_or("device")?.parse()?;
    let revoked = rig.revoke(approver, &key, &token).await;
    assert_eq!(revoked.status(), StatusCode::OK);
    post(133, MOVE, Some(101));
    is("133", "101 reply v1 pending").await;

    // The channel is followed until its last trade has ended.
    for trade in rig.ledger().trades.values_mut() {
        trade["phase"] = "closed".into();
    }
    eventually("the channel is not followed any more", || async {
        rig.copier.channels_changed();
        (followed() == 0).then_some(())
    })
    .await;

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
    rig.ledger().no_cancel = Some("busy");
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
    Ok(())
}

impl Rig {
    /// What the broker was asked, in order: the id, the target, the link and
    /// the actions of every follow-up that is not the cancel of a stop.
    fn asked(&self) -> Vec<String> {
        let ledger = self.ledger();
        let sent = ledger.sent.iter().filter(|r| r["kind"] == "followup");
        sent.map(|r| &r["request"])
            .filter(|r| r["link"] != "delete")
            .map(|r| {
                let text = |key: &str| r[key].as_str().unwrap_or_default().to_owned();
                let (id, target, link) =
                    (text("message_id"), text("target_message_id"), text("link"));
                format!("{id} {target} {link} {}", r["actions"]).replace('"', "")
            })
            .collect()
    }

    /// How often a follow-up was sent.
    fn times(&self, id: &str) -> usize {
        let asked = self.asked();
        asked
            .iter()
            .filter(|a| a.split(' ').next() == Some(id))
            .count()
    }

    fn say(&self, id: u64, text: &str, reply_to: Option<u64>) {
        let message = Message {
            content: Some(text.into()),
            reply_to: reply_to.map(snowflake),
            ..message(id)
        };
        self.ingest.hub.publish(EventKind::Create, false, message);
    }

    fn edit(&self, id: u64, text: &str, reply_to: Option<u64>) -> String {
        let at = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        let message = Message {
            content: Some(text.into()),
            reply_to: reply_to.map(snowflake),
            edited_at_ms: Some(at),
            ..message(id)
        };
        self.ingest.hub.publish(EventKind::Update, false, message);
        format!("{id}-e{at}")
    }

    fn delete(&self, id: u64) {
        let (kind, message) = (EventKind::Delete, message(id));
        self.ingest.hub.publish(kind, false, message);
    }

    /// Result and reason of a follow-up.
    async fn ends(&self, id: &str, expected: &str) {
        eventually(&format!("{id} ends as {expected}"), || async {
            let text = self.followup(id).await?;
            (text.split_once(" v1 ")?.1 == expected).then_some(())
        })
        .await
    }

    async fn arrives(&self, id: &str) {
        eventually(&format!("{id} is at the broker"), || async {
            (self.times(id) > 0).then_some(())
        })
        .await
    }
}

/// Without a reply nothing is linked to a message from before this.
async fn after_the_first_gap() {
    tokio::time::sleep(std::time::Duration::from_secs(17)).await;
}

async fn pause(seconds: u64) {
    tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_follow_up_is_carried_out_once() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(LATER);
    after_the_first_gap().await;
    rig.post(201);
    rig.becomes("201", "accepted", "").await;
    pause(1).await;

    // Every action, as a reply, without one, and as a reply to a follow-up.
    for (id, text, reply_to) in [
        (202, "sl to entry", Some(201)),
        (203, "tp1 hit", None),
        (204, "trim some", Some(203)),
        (205, "sl 2410", Some(201)),
        (206, "close 50%", Some(201)),
        (207, "cancel", Some(201)),
    ] {
        rig.say(id, text, reply_to);
        rig.ends(&id.to_string(), "applied").await;
    }
    assert_eq!(
        rig.asked(),
        [
            "202 201 reply [move_sl_to_entry]",
            "203 201 last_signal [tp1_hit]",
            "204 201 reply [trim_some]",
            "205 201 reply [{update_sl:2410}]",
            "206 201 reply [{close_partial:50}]",
            "207 201 reply [cancel]",
        ]
    );

    // The answer is lost. Carried out: not again. Not carried out: again, but
    // not while it may still run, and nothing else leaves until then.
    rig.ledger().lost.insert("210".into());
    rig.say(210, "close 25%", Some(201));
    rig.ends("210", "handled").await;
    {
        let mut ledger = rig.ledger();
        ledger.failing.insert("211".into(), "timeout");
        ledger.running.insert("201".into());
    }
    rig.say(211, "sl 2411", Some(201));
    rig.arrives("211").await;
    rig.say(212, "sl 2412", Some(201));
    pause(3).await;
    assert_eq!((rig.times("211"), rig.times("212")), (1, 0));
    rig.ledger().running.clear();
    rig.ends("212", "applied").await;
    rig.ends("211", "applied").await;
    for (id, times) in [("210", 1), ("211", 2), ("212", 1)] {
        assert_eq!(rig.times(id), times, "{id}");
    }
    rig.ledger().failing.insert("213".into(), "busy");
    rig.say(213, "sl 2413", Some(201));
    rig.ends("213", "applied").await;
    assert_eq!(rig.times("213"), 2);

    // Edited after it was carried out, known or not yet known.
    const EDIT: &str = "The edit was not followed";
    let again = rig.edit(213, "sl 2413", Some(201));
    rig.ends(&again, "skipped already_sent").await;
    pause(2).await;
    assert_eq!(rig.told(EDIT), 0);
    {
        let mut ledger = rig.ledger();
        ledger.lost.insert("214".into());
        ledger.running.insert("201".into());
    }
    rig.say(214, "sl 2414", Some(201));
    rig.arrives("214").await;
    let edited = rig.edit(214, "sl 2415", Some(201));
    rig.ends(&edited, "pending").await;
    pause(3).await;
    assert_eq!(rig.times(&edited), 0);
    rig.ledger().running.clear();
    rig.ends(&edited, "duplicate").await;
    rig.ends("214", "handled").await;
    rig.is_told(EDIT).await;

    // Left out, refused, and two open trades.
    let left_out = json!([{"action": "move_sl_to_entry", "reason": "no_position"}]);
    rig.ledger().left_out.insert("215".into(), left_out);
    rig.say(215, "sl to entry", Some(201));
    rig.ends("215", "applied").await;
    rig.is_told("only in part, or not at all").await;
    rig.ledger()
        .refusing
        .insert("216".into(), "unknown_strategy");
    rig.say(216, "sl to entry", Some(201));
    rig.ends("216", "failed unknown_strategy").await;
    rig.is_told("could not be carried out").await;
    rig.post(220);
    rig.becomes("220", "accepted", "").await;
    pause(1).await;
    rig.say(221, "sl to entry", None);
    rig.ends("221", "not_unique").await;
    rig.is_told("more than one open trade").await;

    // After a halt risk can still be taken away.
    let halt = Some(json!({"flatten": false}));
    assert_eq!(rig.call(("POST", "/halt"), halt).await.0, StatusCode::OK);
    rig.say(222, "close all", Some(201));
    rig.ends("222", "applied").await;
    // Its trade is closed, also if the other one is still open.
    rig.say(223, "sl to entry", Some(201));
    eventually("223 has ended", || async {
        let ended = rig.followup("223").await?;
        ended.ends_with("no_open_trade").then_some(())
    })
    .await;

    // Nothing leaves for production, also with a trade there.
    let open = serde_json::to_string(&trade("230"))?;
    rig.ledger().trades.insert("230".into(), trade("230"));
    let entry = store::NewDispatch {
        id: "production:230".into(),
        message_id: "230".into(),
        channel_id: "11".into(),
        environment: store::Environment::Production,
        config_version: 1,
        intent: intent(),
        edited_at: None,
    };
    let now = OffsetDateTime::now_utc();
    assert!(store::add_entry(&rig.db, &entry).await?);
    assert!(store::mark_sent(&rig.db, &entry.id, now).await?);
    let settled = store::Settled {
        result: "accepted",
        reason: None,
        trade: Some(&open),
    };
    assert!(store::settle(&rig.db, &entry.id, &settled, now).await?);
    let asked = store::NewFollowup {
        id: "production:231".into(),
        environment: store::Environment::Production,
        ..recorded("231", "230", Action::CloseAll)
    };
    store::add_followup(&rig.db, &asked, None).await?;
    eventually("production is refused", || async {
        let rows = store::followups_of(&rig.db, "231").await.unwrap();
        (rows[0].reason.as_deref() == Some("production_off")).then_some(())
    })
    .await;
    let sent = rig.ledger().sent.clone();
    assert!(sent
        .iter()
        .all(|r| r["request"]["environment"] == "simulation"));
    for text in [
        EDIT,
        "only in part, or not at all",
        "more than one open trade",
    ] {
        assert_eq!(rig.told(text), 1, "{text}");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_follow_up_waits_for_its_entry_and_can_be_taken_back(
) -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(LATER);
    after_the_first_gap().await;
    rig.post(301);
    rig.becomes("301", "accepted", "").await;

    // The entry gets a slow answer. Another trade does not wait for it.
    rig.ledger().held.insert("302".into());
    rig.post(302);
    eventually("302 is at the broker", || async {
        rig.opened().iter().any(|id| id == "302").then_some(())
    })
    .await;
    rig.say(303, "sl 2420", Some(302));
    rig.say(304, "sl 2421", Some(302));
    rig.say(305, "trim some", Some(302));
    rig.say(306, "sl to entry", Some(301));
    rig.ends("306", "applied").await;
    // Taken back, and changed, before they left.
    rig.delete(303);
    rig.ends("303", "skipped deleted").await;
    let edited = rig.edit(304, "sl 2422", Some(302));
    rig.ends("304", "skipped superseded").await;
    assert_eq!(rig.asked().len(), 1);
    rig.ledger().held.remove("302");
    rig.ends(&edited, "applied").await;
    rig.ends("305", "applied").await;
    assert_eq!(
        rig.asked()[1..],
        [
            "305 302 reply [trim_some]".to_owned(),
            format!("{edited} 302 reply [{{update_sl:2422}}]"),
        ]
    );

    // Deleted and edited while the broker is at it: neither is sent again.
    rig.ledger().held.insert("310".into());
    rig.say(310, "sl 2430", Some(301));
    rig.arrives("310").await;
    rig.delete(310);
    rig.ends("310", "outcome_unknown deleted").await;
    rig.ledger().held.remove("310");
    rig.ends("310", "applied").await;
    for (id, code) in [("311", "deleted"), ("312", "superseded")] {
        rig.ledger().failing.insert(id.into(), "timeout");
        rig.ledger().running.insert("301".into());
        rig.say(id.parse()?, "sl 2431", Some(301));
        rig.arrives(id).await;
        let newer = match code {
            "deleted" => {
                rig.delete(311);
                None
            }
            _ => Some(rig.edit(312, "sl 2432", Some(301))),
        };
        let unknown = format!("outcome_unknown {code}");
        rig.ends(id, &unknown).await;
        rig.ledger().running.clear();
        rig.ends(id, &format!("skipped {code}")).await;
        if let Some(newer) = newer {
            rig.ends(&newer, "applied").await;
        }
        assert_eq!(rig.times(id), 1);
    }

    // An entry that never opened takes its follow-up along, and a close never
    // lets it open afterwards.
    rig.ledger().refusing.insert("320".into(), "busy");
    rig.post(320);
    eventually("320 is known", || rig.row("320")).await;
    rig.say(321, "close all", Some(320));
    rig.ends("321", "skipped target_not_traded").await;
    rig.is_told("not clear which open trade").await;
    rig.ledger().refusing.clear();
    rig.becomes("320", "skipped", "followed_up").await;
    {
        let mut ledger = rig.ledger();
        ledger.failing.insert("322".into(), "timeout");
        ledger.running.insert("322".into());
    }
    rig.post(322);
    eventually("322 is at the broker", || async {
        rig.opened().iter().any(|id| id == "322").then_some(())
    })
    .await;
    rig.say(323, "sl 2440", Some(322));
    rig.say(324, "close all", Some(322));
    pause(3).await;
    assert_eq!(rig.times("324"), 0);
    rig.ledger().running.clear();
    rig.ends("323", "skipped target_not_traded").await;
    rig.ends("324", "skipped target_not_traded").await;
    assert_eq!(rig.opened().iter().filter(|id| *id == "322").count(), 1);

    // A close goes before what came earlier for the same trade.
    rig.ledger().held.insert("325".into());
    rig.post(325);
    eventually("325 is at the broker", || async {
        rig.opened().iter().any(|id| id == "325").then_some(())
    })
    .await;
    rig.say(326, "sl 2441", Some(325));
    rig.say(327, "close all", Some(325));
    eventually("327 is kept", || rig.followup("327")).await;
    rig.ledger().held.remove("325");
    rig.ends("327", "applied").await;
    eventually("326 has ended", || async {
        let ended = rig.followup("326").await?;
        ended.ends_with("no_open_trade").then_some(())
    })
    .await;
    let asked = rig.asked();
    let at = |id: &str| asked.iter().position(|a| a.starts_with(id));
    assert!(at("326").is_none_or(|small| at("327") < Some(small)));

    // Stopped: the cancels find a slot while a follow-up gets no answer, and
    // the open trade can still be closed.
    rig.ledger().held.insert("330".into());
    rig.say(330, "sl 2450", Some(301));
    rig.arrives("330").await;
    rig.say(331, "close all", Some(302));
    for id in ["301", "302"] {
        rig.ledger().trades.get_mut(id).ok_or("trade")?["entries_resting"] = true.into();
    }
    assert_eq!(rig.stop().await.0, StatusCode::OK);
    eventually("both are cancelled", || async {
        let ledger = rig.ledger();
        let resting = |id: &str| ledger.trades[id]["entries_resting"] == true;
        (!resting("301") && !resting("302")).then_some(())
    })
    .await;
    assert_eq!(rig.times("331"), 0);
    rig.ledger().held.remove("330");
    rig.ends("330", "applied").await;
    rig.ends("331", "applied").await;
    Ok(())
}

fn intent() -> jarvis_signal_template::Intent {
    serde_json::from_value(json!({
        "instrument": "XAUUSD", "side": "buy", "entry": "market", "sl": "2400", "tps": ["2500"],
    }))
    .unwrap()
}

/// A follow-up posted now, as the reader records it.
fn recorded(id: &str, target: &str, action: Action) -> store::NewFollowup {
    store::NewFollowup {
        id: format!("simulation:{id}"),
        message_id: id.split('-').next().unwrap().into(),
        target_message_id: Some(target.into()),
        channel_id: "11".into(),
        environment: store::Environment::Simulation,
        link: jarvis_copier_protocol::Link::Reply,
        actions: vec![action],
        config_version: 1,
        posted_at: OffsetDateTime::now_utc(),
        edited_at: None,
    }
}

/// Core stopped at every step, and starts again.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn follow_ups_go_on_after_a_restart() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    let db = &rig.db;
    let now = OffsetDateTime::now_utc();
    for id in ["401", "410", "412"] {
        let open = trade(id);
        let entry = store::NewDispatch {
            id: format!("simulation:{id}"),
            message_id: id.into(),
            channel_id: "11".into(),
            environment: store::Environment::Simulation,
            config_version: 1,
            intent: intent(),
            edited_at: None,
        };
        assert!(store::add_entry(db, &entry).await?);
        assert!(store::mark_sent(db, &entry.id, now).await?);
        let text = open.to_string();
        let settled = store::Settled {
            result: "accepted",
            reason: None,
            trade: Some(&text),
        };
        assert!(store::settle(db, &entry.id, &settled, now).await?);
        rig.ledger().trades.insert(id.into(), open);
    }
    {
        let mut ledger = rig.ledger();
        ledger.running.insert("401".into());
        ledger.handled.extend(["404".into(), "413".into()]);
    }

    let stop = |sl: i64| Action::UpdateSl(sl.into());
    let add = |followup: store::NewFollowup| async move {
        store::add_followup(db, &followup, None).await.unwrap();
    };
    let sent = |id: &'static str| async move {
        assert!(store::mark_followup_sent(db, id, now).await.unwrap());
    };
    // Waiting, and waiting since long ago.
    add(recorded("402", "401", stop(2402))).await;
    add(store::NewFollowup {
        posted_at: now - Duration::seconds(700),
        ..recorded("403", "401", Action::ClosePartial(50.into()))
    })
    .await;
    // On its way: carried out, or not.
    add(recorded("404", "401", stop(2404))).await;
    sent("simulation:404").await;
    add(recorded("405", "401", stop(2405))).await;
    sent("simulation:405").await;
    // Edited or deleted after that.
    add(recorded("406", "401", stop(2406))).await;
    sent("simulation:406").await;
    add(recorded("406-e5", "401", stop(2407))).await;
    add(recorded("408", "401", stop(2408))).await;
    sent("simulation:408").await;
    store::skip_followups(db, "408", "deleted").await?;
    // A close is never too late. It left before the restart: one got lost, and
    // the other was carried out.
    for (id, target) in [("411", "410"), ("413", "412")] {
        add(store::NewFollowup {
            posted_at: now - Duration::seconds(1300),
            ..recorded(id, target, Action::CloseAll)
        })
        .await;
    }
    sent("simulation:411").await;
    sent("simulation:413").await;

    rig.start(LATER);
    // The channel was approved just before, which counts as a gap.
    rig.is_told("may have been missed").await;
    rig.ends("403", "skipped late").await;
    rig.is_told("came in too late").await;
    pause(3).await;
    assert_eq!(rig.asked(), Vec::<String>::new());
    rig.ledger().running.clear();
    for (id, end) in [
        ("402", "applied"),
        ("404", "handled"),
        ("405", "applied"),
        ("406", "skipped superseded"),
        ("406-e5", "applied"),
        ("408", "skipped deleted"),
        ("411", "applied"),
        ("413", "handled"),
    ] {
        rig.ends(id, end).await;
    }
    let mut asked = rig.asked();
    asked.sort();
    assert_eq!(
        asked,
        [
            "402 401 reply [{update_sl:2402}]",
            "405 401 reply [{update_sl:2405}]",
            "406-e5 401 reply [{update_sl:2407}]",
            "411 410 reply [close_all]",
        ]
    );
    // Also the one whose answer was lost.
    rig.is_told("carried out 21 minutes late").await;
    rig.is_told_all("413").await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn the_owner_hears_what_was_not_carried_out() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(worker::Limits {
        unconfirmed: std::time::Duration::from_secs(4),
        ..LATER
    });
    after_the_first_gap().await;
    const MISSED: &str = "may have been missed";
    const UNCLEAR: &str = "not clear which open trade";
    const UNCONFIRMED: &str = "not confirmed that an instruction";
    const ENTRY: &str = "An entry was edited into something else";
    // Nothing is open, so nothing matters.
    rig.say(500, "close all", None);
    eventually("500 is kept", || rig.followup("500")).await;
    pause(1).await;
    rig.post(501);
    rig.becomes("501", "accepted", "").await;
    pause(2).await;
    for text in [MISSED, UNCLEAR] {
        assert_eq!(rig.told(text), 0, "{text}");
    }

    let missed = jarvis_signal_ingest::GapReason::Undecodable;
    rig.ingest.hub.gap(missed, snowflake(11));
    rig.say(502, "close all", None);
    rig.is_told(MISSED).await;
    rig.is_told(UNCLEAR).await;
    rig.edit(501, "sl to entry", None);
    rig.is_told(ENTRY).await;

    // Busy for too long: a close goes on, and another stop is given up.
    for id in ["510", "511"] {
        rig.ledger().refusing.insert(id.into(), "busy");
    }
    rig.say(510, "sl 2410", Some(501));
    rig.ends("510", "skipped gave_up").await;
    rig.is_told(UNCONFIRMED).await;
    rig.say(511, "close all", Some(501));
    rig.arrives("511").await;
    pause(6).await;
    rig.ledger().refusing.clear();
    rig.ends("511", "applied").await;
    for text in [MISSED, UNCLEAR, ENTRY] {
        assert_eq!(rig.told(text), 1, "{text}");
    }
    Ok(())
}

/// A close is never too late, so it waits until the broker has a key again.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_close_waits_for_a_key() -> Result<(), Box<dyn std::error::Error>> {
    const FAILED: &str = "could not be carried out";
    const UNCONFIRMED: &str = "not confirmed that an instruction";
    let rig = Rig::new().await?;
    rig.start(worker::Limits {
        unconfirmed: std::time::Duration::from_secs(4),
        ..LATER
    });
    rig.post(520);
    rig.becomes("520", "accepted", "").await;
    for id in ["521", "522", "523"] {
        rig.ledger()
            .refusing
            .insert(id.into(), "credentials_missing");
    }
    rig.say(521, "sl 2410", Some(520));
    rig.ends("521", "failed credentials_missing").await;
    rig.is_told(FAILED).await;
    rig.post(522);
    rig.becomes("522", "failed", "credentials_missing").await;

    rig.say(523, "close all", Some(520));
    rig.arrives("523").await;
    rig.is_told(UNCONFIRMED).await;
    pause(3).await;
    rig.ends("523", "pending").await;
    assert_eq!(rig.ledger().trades["520"]["phase"], "open");
    rig.ledger().refusing.clear();
    rig.ends("523", "applied").await;
    assert_eq!(rig.ledger().trades["520"]["phase"], "closed");
    assert_eq!((rig.told(UNCONFIRMED), rig.told(FAILED)), (1, 1));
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

/// The broker took it, and WEEX refused it: nothing was left out, and only the
/// trade says so.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn what_the_exchange_refused_is_told_once() -> Result<(), Box<dyn std::error::Error>> {
    for (text, issue, lost) in [
        ("close 50%", "partial_close_failed", false),
        ("close all", "foreign_quantity", false),
        ("close all", "close_failed", true),
    ] {
        let rig = Rig::new().await?;
        rig.start(LATER);
        after_the_first_gap().await;
        rig.post(601);
        rig.becomes("601", "accepted", "").await;
        {
            let mut ledger = rig.ledger();
            ledger.trades.get_mut("601").ok_or("trade")?["issue"] = issue.into();
            if lost {
                ledger.lost.insert("602".into());
            }
        }
        rig.say(602, text, Some(601));
        let result = if lost { "handled" } else { "applied" };
        rig.ends("602", &format!("{result} {issue}")).await;
        const PART: &str = "only in part, or not at all";
        rig.is_told(PART).await;
        eventually("it is not told again", || async {
            let untold = store::untold_followups(&rig.db).await.unwrap();
            untold.is_empty().then_some(())
        })
        .await;
        assert_eq!(rig.told(PART), 1, "{issue}");
        assert_eq!(rig.times("602"), 1, "{issue}");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn follow_ups_go_on_after_a_revocation() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(worker::Limits {
        compare: std::time::Duration::ZERO,
        ..LATER
    });
    after_the_first_gap().await;
    for id in [701, 702] {
        rig.post(id);
        rig.becomes(&id.to_string(), "accepted", "").await;
    }

    // A newer text of the first one is known, and nothing was done with it
    // yet. What is for the other trade does not wait for that.
    rig.ledger().no_cancel = Some("busy");
    rig.say(703, "sl 2403", Some(701));
    rig.arrives("703").await;
    rig.db
        .query("UPDATE copier_signals SET edited_at = time::now() WHERE record::id(id) = $id")
        .bind_vars(json!({"id": "703"}))
        .await?
        .check()?;
    pause(1).await;
    let times = rig.times("703");
    rig.ledger().no_cancel = None;
    rig.say(704, "sl 2404", Some(702));
    // It comes after the first one, so that one was tried before it.
    rig.ends("704", "applied").await;
    assert_eq!(rig.times("703"), times);
    rig.ends("703", "pending").await;
    rig.delete(703);
    rig.ends("703", "skipped deleted").await;

    // One whose answer was lost, and one that waits for that.
    {
        let mut ledger = rig.ledger();
        ledger.failing.insert("705".into(), "timeout");
        ledger.running.insert("701".into());
    }
    rig.say(705, "sl 2405", Some(701));
    rig.arrives("705").await;
    rig.say(706, "sl 2406", Some(702));
    rig.ends("706", "pending").await;
    let (_, key, token) = rig.device().await;
    let approver: Uuid = rig.me["device_id"].as_str().ok_or("device")?.parse()?;
    let revoked = rig.revoke(approver, &key, &token).await;
    assert_eq!(revoked.status(), StatusCode::OK);
    rig.ledger().running.clear();
    for (id, times) in [("705", 2), ("706", 1)] {
        rig.ends(id, "applied").await;
        assert_eq!(rig.times(id), times, "{id}");
    }
    const REVOKED: &str = "The device that approved a copied channel was revoked";
    rig.is_told(REVOKED).await;
    // Also one from after it. A new entry is read, and does not leave.
    rig.say(707, "sl 2407", Some(701));
    rig.ends("707", "applied").await;
    rig.post(708);
    pause(1).await;
    rig.say(709, "sl 2409", None);
    rig.ends("709", "skipped target_not_traded").await;
    // The signals themselves are followed too: a new stop-loss and a deletion
    // for the trade that is open, and nothing for the one that never left.
    let unsent = rig.edit(708, "buy gold sl 2410 tp 2500", None);
    let tighter = rig.edit(702, "buy gold sl 2411 tp 2500", None);
    rig.ends(&tighter, "applied").await;
    rig.delete(708);
    rig.delete(702);
    rig.ends("702-d", "applied").await;
    let sent = [format!("{tighter} [{{update_sl:2411}}]")];
    assert_eq!(changes(&rig, "edit"), sent);
    assert_eq!(changes(&rig, "delete"), ["702-d [cancel]"]);
    for id in [&unsent, "708-d"] {
        assert_eq!(rig.followup(id).await, None, "{id}");
    }
    for id in [&unsent, "708"] {
        assert_eq!(rig.row(id).await, None, "{id}");
    }
    assert_eq!(rig.opened(), ["701", "702"]);

    // A close that fails only after the broker answered.
    rig.ledger().trades.get_mut("701").ok_or("trade")?["issue"] = "close_failed".into();
    rig.is_told(NOT_CLOSED).await;
    assert_eq!(rig.told(REVOKED), 1);
    const INVALID: &str = "its approval does not verify";
    assert_eq!(rig.told(INVALID), 0);

    // Without a good signature nothing leaves, and nothing is read.
    rig.ledger().no_cancel = Some("busy");
    rig.say(710, "sl 2410", Some(702));
    rig.arrives("710").await;
    rig.db
        .query("UPDATE copier_approvals SET signed = '{}'")
        .await?
        .check()?;
    rig.ends("710", "skipped config_refused").await;
    rig.say(711, "sl 2411", Some(702));
    rig.is_told("approval its trade was opened with no longer counts")
        .await;
    rig.is_told(INVALID).await;
    assert_eq!(rig.followup("711").await, None);
    assert_eq!(rig.told(REVOKED), 1);
    Ok(())
}

/// The reader also needs the active version, so the owner is not told that
/// instructions are followed when that one does not count at all.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn an_active_version_from_after_the_revocation_is_invalid(
) -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(worker::Limits {
        compare: std::time::Duration::ZERO,
        ..LATER
    });
    rig.post(725);
    rig.becomes("725", "accepted", "").await;
    let mut document: Value = serde_json::from_str(&rig.document)?;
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
    let approved = rig.approve_as(2, &document, rig.document.as_bytes()).await;
    assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
    rig.db
        .query("UPDATE copier_approvals SET approved_at = approved_at + 1h WHERE version = 2")
        .await?
        .check()?;
    let (_, key, token) = rig.device().await;
    let approver: Uuid = rig.me["device_id"].as_str().ok_or("device")?.parse()?;
    let revoked = rig.revoke(approver, &key, &token).await;
    assert_eq!(revoked.status(), StatusCode::OK);
    rig.is_told("its approval does not verify").await;
    assert_eq!(rig.told("The device that approved a copied channel"), 0);
    rig.say(726, "sl 2410", Some(725));
    pause(2).await;
    assert_eq!(rig.followup("726").await, None);
    Ok(())
}

const NOT_CLOSED: &str = "has not been able to close a copied trade";

/// The broker can fail to close a position without saying so.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_position_that_does_not_close_is_told_once() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(worker::Limits {
        unconfirmed: std::time::Duration::from_secs(2),
        ..LATER
    });
    rig.post(720);
    rig.becomes("720", "accepted", "").await;
    let becomes = |remaining: &str, issue: Value| {
        let mut ledger = rig.ledger();
        let trade = ledger.trades.get_mut("720").unwrap();
        trade["phase"] = "closing".into();
        trade["remaining"] = remaining.into();
        trade["issue"] = issue;
    };
    let rounds = |seconds| {
        let rig = &rig;
        async move {
            for _ in 0..seconds {
                rig.copier.channels_changed();
                pause(1).await;
            }
        }
    };
    // Closed on the exchange, only not tidied up yet.
    becomes("0", Value::Null);
    rounds(6).await;
    assert_eq!(rig.told(NOT_CLOSED), 0);

    becomes("3", Value::Null);
    rounds(6).await;
    rig.is_told(NOT_CLOSED).await;
    // The notifier itself lets one through each minute.
    for _ in 0..8 {
        becomes("3", "close_failed".into());
        rounds(4).await;
        becomes("3", "order_unresolved".into());
        rounds(4).await;
    }
    assert_eq!(rig.told(NOT_CLOSED), 1);
    Ok(())
}

/// An outage of the exchange is one alert, however many trades are open.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn trades_that_are_not_confirmed_are_told_together() -> Result<(), Box<dyn std::error::Error>>
{
    const UNCONFIRMED: &str = "not been able to confirm one or more copied trades";
    const AGAIN: &str = "are confirmed again";
    let rig = Rig::new().await?;
    rig.start(LATER);
    for id in [730, 731, 732] {
        rig.post(id);
        rig.becomes(&id.to_string(), "accepted", "").await;
    }
    // Two positions and a waiting entry, all changed at once.
    let are = |times: [Value; 3]| {
        let mut ledger = rig.ledger();
        for ((id, filled), at) in [("730", "1"), ("731", "1"), ("732", "0")]
            .into_iter()
            .zip(times)
        {
            let trade = ledger.trades.get_mut(id).unwrap();
            trade["filled"] = filled.into();
            trade["remaining"] = filled.into();
            trade["stop_confirmed_at_ms"] = if filled == "0" {
                Value::Null
            } else {
                at.clone()
            };
            trade["read_at_ms"] = at;
        }
    };
    async fn rounds(rig: &Rig) {
        for _ in 0..4 {
            rig.copier.channels_changed();
            pause(1).await;
        }
    }
    // A short gap, a broker that just started, and an entry without a fill.
    are([minutes_ago(1), Value::Null, minutes_ago(0)]);
    rounds(&rig).await;
    assert_eq!(rig.told(UNCONFIRMED), 0);

    are([minutes_ago(5), minutes_ago(9), minutes_ago(7)]);
    rounds(&rig).await;
    rig.is_told(UNCONFIRMED).await;
    assert_eq!(rig.told("for at least 9 minutes"), 1);

    // Not before the last one is confirmed.
    are([minutes_ago(0), minutes_ago(0), minutes_ago(7)]);
    rounds(&rig).await;
    assert_eq!(rig.told(AGAIN), 0);
    are([0, 0, 0].map(minutes_ago));
    rounds(&rig).await;
    rig.is_told(AGAIN).await;
    rounds(&rig).await;
    assert_eq!((rig.told(UNCONFIRMED), rig.told(AGAIN)), (1, 1));

    // A trade that is gone is not confirmed again.
    let rig = Rig::new().await?;
    rig.start(LATER);
    rig.post(740);
    rig.becomes("740", "accepted", "").await;
    rig.ledger().trades.get_mut("740").ok_or("trade")?["read_at_ms"] = minutes_ago(5);
    rounds(&rig).await;
    rig.is_told(UNCONFIRMED).await;
    rig.ledger().trades.remove("740");
    rounds(&rig).await;
    rig.is_told("no longer knows one or more copied trades")
        .await;
    rounds(&rig).await;
    assert_eq!(rig.told(AGAIN), 0);

    // The last late trade is confirmed while another gives an error, and then
    // the broker cannot read its ledger: that says nothing about the other.
    let rig = Rig::new().await?;
    rig.start(LATER);
    for id in [750, 751] {
        rig.post(id);
        rig.becomes(&id.to_string(), "accepted", "").await;
    }
    rig.ledger().trades.get_mut("750").ok_or("trade")?["read_at_ms"] = minutes_ago(5);
    rounds(&rig).await;
    rig.is_told(UNCONFIRMED).await;
    {
        let mut ledger = rig.ledger();
        ledger.trades.get_mut("750").ok_or("trade")?["read_at_ms"] = minutes_ago(0);
        ledger.hidden.insert("751".into(), "exchange_unavailable");
    }
    rounds(&rig).await;
    rig.ledger().hidden = ["750", "751"]
        .map(|id| (id.to_owned(), "ledger_too_new"))
        .into();
    rounds(&rig).await;
    assert_eq!(rig.told(AGAIN), 0);
    rig.ledger().hidden.clear();
    rounds(&rig).await;
    rig.is_told(AGAIN).await;
    Ok(())
}

/// Every follow-up with this link that the broker got, as "id actions".
fn changes(rig: &Rig, link: &str) -> Vec<String> {
    let ledger = rig.ledger();
    let sent = ledger.sent.iter().filter(|r| r["kind"] == "followup");
    sent.map(|r| &r["request"])
        .filter(|r| r["link"] == link)
        .map(|r| format!("{} {}", r["message_id"], r["actions"]).replace('"', ""))
        .collect()
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn an_edited_or_deleted_entry_changes_only_its_own_trade(
) -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(LATER);
    for id in 801..=805 {
        rig.post(id);
        rig.becomes(&id.to_string(), "accepted", "").await;
    }

    // A new stop-loss, and another one after that.
    let first = rig.edit(801, "buy gold sl 2410 tp 2500", None);
    rig.ends(&first, "applied").await;
    let second = rig.edit(801, "buy gold sl 2405 tp 2500", None);
    rig.ends(&second, "applied").await;
    // Another side, no entry any more, and new targets: nothing is sent.
    const ELSE: &str = "An entry was edited into something else";
    const TARGETS: &str = "New targets and entry prices are not followed";
    for (id, text, reason) in [
        (802, "sell gold sl 2600 tp 2500", "edited_entry"),
        (803, "cancelled", "edited_entry"),
        (804, "buy gold sl 2400 tp 2600", "edit_not_followed"),
    ] {
        let edited = rig.edit(id, text, None);
        rig.ends(&edited, &format!("skipped {reason}")).await;
    }
    rig.is_told(ELSE).await;
    rig.is_told(TARGETS).await;
    // The same words again ask for nothing.
    let same = rig.edit(805, SECRET_TEXT, None);

    // Deleted: only what waits is cancelled, once.
    rig.delete(802);
    rig.ends("802-d", "applied").await;
    assert_eq!(rig.followup(&same).await, None);
    assert_eq!(
        changes(&rig, "edit"),
        [
            format!("{first} [{{update_sl:2410}}]"),
            format!("{second} [{{update_sl:2405}}]"),
        ]
    );
    assert_eq!(changes(&rig, "delete"), ["802-d [cancel]"]);
    assert_eq!(rig.ledger().trades["802"]["phase"], "open");
    Ok(())
}

/// The change comes while it is not known what became of the entry.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_change_waits_for_the_entry_it_is_about() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(LATER);
    rig.post(810);
    rig.becomes("810", "accepted", "").await;

    // It opens after all.
    for id in ["811", "812"] {
        rig.ledger().held.insert(id.into());
    }
    let leaves = |id: &'static str| {
        let rig = &rig;
        async move {
            eventually(&format!("{id} is at the broker"), || async {
                rig.opened().iter().any(|sent| sent == id).then_some(())
            })
            .await
        }
    };
    rig.post(811);
    leaves("811").await;
    let edited = rig.edit(811, "buy gold sl 2411 tp 2500", None);
    rig.ends(&edited, "pending").await;
    rig.ledger().held.remove("811");
    rig.ends(&edited, "applied").await;
    rig.post(812);
    leaves("812").await;
    rig.delete(812);
    rig.ends("812-d", "pending").await;
    rig.ledger().held.remove("812");
    rig.ends("812-d", "applied").await;

    // It opened nothing. The edited text is not sent, and the owner hears it.
    const NOT_SENT: &str = "the edited entry was not sent either";
    for (id, text) in [
        ("813", "buy gold sl 2413 tp 2500"),
        ("814", "buy gold sl 2400 tp 2600"),
    ] {
        rig.ledger().failing.insert(id.into(), "timeout");
        rig.ledger().running.insert(id.into());
        rig.post(id.parse()?);
        eventually(&format!("{id} is at the broker"), || async {
            rig.opened().iter().any(|sent| sent == id).then_some(())
        })
        .await;
        let edited = rig.edit(id.parse()?, text, None);
        rig.ends(&edited, "pending").await;
        rig.ledger().running.clear();
        rig.ends(&edited, "skipped target_not_traded").await;
        rig.becomes(id, "skipped", "superseded").await;
        assert_eq!(rig.opened().iter().filter(|sent| *sent == id).count(), 1);
    }
    rig.is_told(NOT_SENT).await;
    assert_eq!(changes(&rig, "edit").len(), 1);
    Ok(())
}

/// Make a message of the past of one that is known already.
async fn move_back(rig: &Rig, table: &str, fields: &[&str], id: &str) {
    let set: Vec<_> = fields.iter().map(|f| format!("{f} = {f} - 1h")).collect();
    let set = set.join(", ");
    // Core may be writing the same row.
    eventually("the row is moved back", || async {
        let query = format!("UPDATE {table} SET {set} WHERE record::id(id) = $id");
        let moved = rig.db.query(query).bind_vars(json!({"id": id})).await;
        moved.ok()?.check().ok().map(drop)
    })
    .await;
}

/// The owner chose that closing the whole trade is never too late, but only
/// for the trade it is about.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_late_close_closes_only_its_own_trade() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(LATER);
    after_the_first_gap().await;
    let late = |id: u64, text: &str, reply_to: Option<u64>, minutes: i64| {
        let message = Message {
            content: Some(text.into()),
            reply_to: reply_to.map(snowflake),
            created_at_ms: message(id).created_at_ms - minutes * 60_000,
            ..message(id)
        };
        rig.ingest.hub.publish(EventKind::Create, true, message);
    };
    let phase = |id: &str| rig.ledger().trades[id]["phase"].clone();

    // Fetched later, without a reply.
    rig.post(840);
    rig.becomes("840", "accepted", "").await;
    pause(1).await;
    late(841, "close all", None, 0);
    rig.ends("841", "applied").await;
    assert_eq!(phase("840"), "closed");

    // A newer trade on the same symbol stays out of it.
    for id in [842, 843] {
        rig.post(id);
        rig.becomes(&id.to_string(), "accepted", "").await;
    }
    move_back(&rig, "copier_signals", &["posted_at"], "842").await;
    late(844, "close 50%", Some(842), 30);
    rig.ends("844", "skipped late").await;
    late(845, "close all", Some(842), 120);
    rig.ends("845", "skipped before_entry").await;
    late(846, "close all", Some(843), 30);
    rig.ends("846", "skipped before_entry").await;
    pause(1).await;
    late(847, "close all", None, 0);
    rig.ends("847", "not_unique").await;
    late(848, "close all", Some(842), 30);
    rig.ends("848", "applied").await;
    assert_eq!(phase("842"), "closed");
    assert_eq!(phase("843"), "open");
    rig.is_told("carried out 30 minutes late").await;

    // One that the broker refuses is told as well.
    move_back(&rig, "copier_signals", &["posted_at"], "843").await;
    rig.ledger()
        .refusing
        .insert("849".into(), "invalid_request");
    late(849, "close all", Some(843), 30);
    rig.ends("849", "failed invalid_request").await;
    rig.is_told("30 minutes late, and the trade is not surely closed")
        .await;
    Ok(())
}

/// It goes on also when the broker is away for long.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_close_waits_for_a_broker_that_is_away() -> Result<(), Box<dyn std::error::Error>> {
    let rig = Rig::new().await?;
    rig.start(LATER);
    for id in [850, 851, 852] {
        rig.post(id);
        rig.becomes(&id.to_string(), "accepted", "").await;
    }
    for id in ["853", "854"] {
        rig.ledger()
            .refusing
            .insert(id.into(), "exchange_unavailable");
    }
    rig.say(853, "close all", Some(850));
    rig.say(854, "close all", Some(851));
    for id in ["853", "854"] {
        rig.arrives(id).await;
        let id = format!("simulation:{id}");
        let fields = ["posted_at", "t_added", "t_first_sent"];
        move_back(&rig, "copier_followups", &fields, &id).await;
    }

    // Calmly, and not before what is for another trade.
    pause(3).await;
    let tries = rig.times("853");
    rig.say(855, "sl 2410", Some(852));
    rig.ends("855", "applied").await;
    pause(6).await;
    assert!(rig.times("853") <= tries + 1, "{}", rig.times("853"));
    rig.ends("853", "pending").await;
    rig.is_told("not confirmed that an instruction").await;

    // Taken back while it waited.
    rig.delete(854);
    rig.ends("854", "skipped deleted").await;
    let taken_back = rig.times("854");

    // The broker is back, and its answer is lost.
    {
        let mut ledger = rig.ledger();
        ledger.lost.insert("853".into());
        ledger.refusing.clear();
    }
    rig.ends("853", "handled").await;
    assert_eq!(rig.ledger().trades["850"]["phase"], "closed");
    assert_eq!(rig.ledger().trades["851"]["phase"], "open");
    assert_eq!(rig.times("854"), taken_back);
    // Once, although the owner heard already that it was not confirmed.
    rig.is_told("carried out 6").await;
    rig.is_told_all("853").await;
    pause(3).await;
    assert_eq!(rig.told("carried out 6"), 1);
    Ok(())
}

/// Only the words of the template cancel an entry, and only what waits.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn an_entry_edited_into_a_cancel_is_cancelled() -> Result<(), Box<dyn std::error::Error>> {
    const CANCEL: &str = "cancel";
    const CANCELLED: &str = "An entry was edited into a cancellation";
    let rig = Rig::new().await?;
    rig.start(LATER);
    for id in [830, 831] {
        rig.post(id);
        rig.becomes(&id.to_string(), "accepted", "").await;
    }
    let sent = |id: &str| changes(&rig, "edit").contains(&format!("{id} [cancel]"));

    // Other words do not, also when they are about it.
    for text in ["please do not cancel this one", "nice entry", "close all"] {
        let edited = rig.edit(831, text, None);
        rig.ends(&edited, "skipped edited_entry").await;
    }
    assert_eq!(changes(&rig, "edit"), Vec::<String>::new());
    let edited = rig.edit(830, CANCEL, None);
    rig.ends(&edited, "applied").await;
    assert!(sent(&edited));
    rig.is_told(CANCELLED).await;
    assert_eq!(rig.ledger().trades["830"]["phase"], "open");

    // It waits for an entry whose outcome is unknown.
    rig.ledger().held.insert("832".into());
    rig.post(832);
    eventually("832 is at the broker", || async {
        rig.opened().iter().any(|id| id == "832").then_some(())
    })
    .await;
    let edited = rig.edit(832, CANCEL, None);
    rig.ends(&edited, "pending").await;
    assert!(!sent(&edited));
    rig.ledger().held.remove("832");
    rig.ends(&edited, "applied").await;
    assert!(sent(&edited));

    // One that did not open is not sent again, nor is one that did not leave,
    // also when it is edited back into an entry.
    rig.ledger().failing.insert("833".into(), "timeout");
    rig.ledger().running.insert("833".into());
    rig.post(833);
    eventually("833 is at the broker", || async {
        rig.opened().iter().any(|id| id == "833").then_some(())
    })
    .await;
    let edited = rig.edit(833, CANCEL, None);
    rig.ends(&edited, "pending").await;
    rig.ledger().running.clear();
    rig.ends(&edited, "skipped target_not_traded").await;
    rig.becomes("833", "skipped", "superseded").await;
    rig.ledger().refusing.insert("834".into(), "busy");
    rig.post(834);
    eventually("834 waits", || rig.row("834")).await;
    rig.edit(834, CANCEL, None);
    rig.becomes("834", "skipped", "superseded").await;
    rig.ledger().refusing.clear();
    let before = rig.opened().len();
    for id in [833, 834] {
        let again = rig.edit(id, "buy gold sl 2410 tp 2500", None);
        pause(2).await;
        assert_eq!(rig.row(&again).await, None);
    }
    assert_eq!(rig.opened().len(), before);
    Ok(())
}

/// The broker cancels it. The owner hears why, and nothing opens it again.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn an_entry_with_another_stop_before_its_fill_is_cancelled(
) -> Result<(), Box<dyn std::error::Error>> {
    const CANCELLED: &str = "The stop-loss of an entry was changed before it was filled";
    let rig = Rig::new().await?;
    rig.start(LATER);
    rig.post(840);
    rig.becomes("840", "accepted", "").await;
    let edited = rig.edit(840, "buy gold sl 2410 tp 2500", None);
    let left_out = json!([{"action": {"update_sl": "2410"}, "reason": "entry_cancelled"}]);
    rig.ledger().left_out.insert(edited.clone(), left_out);
    rig.ends(&edited, "applied").await;
    rig.is_told(CANCELLED).await;

    rig.ledger().trades.get_mut("840").unwrap()["phase"] = "closed".into();
    rig.edit(840, "buy gold sl 2405 tp 2500", None);
    rig.say(841, "sl 2406", Some(840));
    pause(3).await;
    assert_eq!(rig.opened(), ["840"]);
    assert_eq!(rig.told(CANCELLED), 1);
    assert_eq!(rig.told("only in part, or not at all"), 0);
    Ok(())
}

/// An edit that cannot be read still says that the text before it is old.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn the_text_before_an_unreadable_edit_is_not_sent() -> Result<(), Box<dyn std::error::Error>>
{
    let rig = Rig::new().await?;
    rig.start(LATER);
    rig.post(820);
    rig.becomes("820", "accepted", "").await;
    let at = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
    let edited = |id: u64| Message {
        content: Some("buy gold sl 2410 tp 2500".into()),
        edited_at_ms: Some(at),
        ..message(id)
    };
    let unreadable = [
        Message {
            created_at_ms: 0,
            ..edited(821)
        },
        Message {
            author_id: None,
            ..edited(822)
        },
    ];
    for message in unreadable {
        rig.ingest.hub.publish(EventKind::Create, true, message);
    }
    rig.post(821);
    rig.post(822);
    rig.post(823);
    rig.becomes("823", "accepted", "").await;
    assert_eq!(rig.opened(), ["820", "823"]);
    // The edit itself can still come.
    let (kind, again) = (EventKind::Update, edited(821));
    rig.ingest.hub.publish(kind, false, again);
    rig.becomes(&format!("821-e{at}"), "accepted", "").await;
    assert_eq!(rig.opened(), ["820", "823", "821"]);
    Ok(())
}
