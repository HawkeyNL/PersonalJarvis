//! Core and the real copier broker together: from a message in the stream to
//! orders on a fake exchange and back. Nothing here can reach WEEX: the only
//! client is one for a port on this machine.

use std::cell::Cell;
use std::future::Future;
use std::os::unix::fs::DirBuilderExt;
use std::panic::{resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::FutureExt;
use jarvis_api::copier::broker::BrokerFailure;
use jarvis_client_core::copier::{CopierEnvironment, MandateOperation, ResumeOperation};
use jarvis_copier_broker::{
    creds::Clients,
    exec::Desk,
    server::{self, Broker},
    signed::PinnedKeys,
    state::{HaltSwitch, Store},
    PerEnvironment,
};
use jarvis_copier_protocol::{
    BrokerError, BrokerRequest, Environment, Mandate, OpenRequest, ReleaseProof, TradePhase,
    TradeStatus,
};
use jarvis_weex::{Client, Credentials};
use rust_decimal::Decimal;
use tokio::net::{UnixListener, UnixStream};
use tokio::{sync::oneshot, task::JoinHandle};

use super::*;
use fake::{d, Fake, Place};

/// The fake exchange of the broker's own tests.
#[allow(dead_code)]
#[path = "../../../../crates/copier-broker/src/exec/fake.rs"]
mod fake;

fn clock_ms() -> u64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as u64
}

const ENTRY: &str = "buy gold sl 49000 tp 51000";
/// Below the price, so its orders wait.
const RESTING: &str = "buy gold 49800-49900 sl 49000 tp 51000";
const TWO_TARGETS: &str = "buy gold 49800-49900 sl 49000 tp 51000 / 52000";
/// Too far from the price for the mandate.
const REFUSED: &str = "buy gold sl 40000 tp 51000";
const STOP_CHANGED: &str = "The stop-loss of an entry was changed before it was filled";

/// What was asked of the broker, and what came of it. Never an approval or
/// its signature.
#[derive(Default)]
struct Wire {
    asked: Vec<String>,
    /// The environment of every order and follow-up.
    environments: Vec<Value>,
    /// The broker carries out the next request of this kind, and its answer
    /// is lost. Then the wire is down.
    lose: Option<&'static str>,
    /// Requests are taken and never reach the broker.
    down: bool,
}

/// A short line for the log of a failure.
fn in_short(request: &Value) -> String {
    let kind = request["kind"].as_str().unwrap_or("?");
    let of = match kind {
        "open" | "followup" => &request["request"],
        _ => request,
    };
    let keys = ["message_id", "target_message_id", "link", "actions"];
    let about = keys.iter().filter(|key| !of[**key].is_null());
    let about: String = about.map(|key| format!(" {}", of[*key])).collect();
    format!("{kind}{about}").replace('"', "")
}

fn outcome(answer: &str) -> String {
    let answer: Value = serde_json::from_str(answer).unwrap_or_default();
    let (ok, error) = (&answer["ok"], &answer["error"]);
    if !error.is_null() {
        return format!("error {}", error["code"]);
    }
    let mut text = "ok".to_owned();
    for key in ["result", "reason", "running", "followup_handled", "skipped"] {
        if !ok[key].is_null() {
            text += &format!(" {key}={}", ok[key]);
        }
    }
    for key in ["phase", "entries_resting", "issue"] {
        if !ok["trade"][key].is_null() {
            text += &format!(" {key}={}", ok["trade"][key]);
        }
    }
    text
}

/// Pass one request on. `None` when it or its answer was lost.
async fn pass_on(wire: Arc<Mutex<Wire>>, core: UnixStream, broker: PathBuf) -> Option<()> {
    let (read, mut write) = core.into_split();
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await.ok()?;
    let request: Value = serde_json::from_str(&line).ok()?;
    let note = |outcome: &str| {
        let line = format!("{} -> {outcome}", in_short(&request));
        let mut wire = wire.lock().unwrap();
        // The same question again says nothing new.
        if matches!(request["kind"].as_str(), Some("open" | "followup"))
            || wire.asked.last() != Some(&line)
        {
            wire.asked.push(line);
        }
    };
    if wire.lock().unwrap().down {
        note("did not arrive");
        return None;
    }
    if !request["request"].is_null() {
        let environment = request["request"]["environment"].clone();
        wire.lock().unwrap().environments.push(environment);
    }
    let mut upstream = UnixStream::connect(broker).await.ok()?;
    upstream.write_all(line.as_bytes()).await.ok()?;
    let mut answer = String::new();
    BufReader::new(upstream).read_line(&mut answer).await.ok()?;
    let lost = {
        let mut wire = wire.lock().unwrap();
        let lost = wire.lose.is_some_and(|kind| request["kind"] == kind);
        if lost {
            (wire.lose, wire.down) = (None, true);
        }
        lost
    };
    if lost {
        note(&format!("{}, answer lost", outcome(&answer)));
        return None;
    }
    if answer.is_empty() {
        note("no answer");
        return None;
    }
    note(&outcome(&answer));
    write.write_all(answer.as_bytes()).await.ok()
}

/// The real broker on its socket, without credentials for production.
struct Running {
    broker: Arc<Broker>,
    stop: oneshot::Sender<()>,
    served: JoinHandle<std::io::Result<()>>,
}

fn start_broker(dir: &Path, port: u16, keys: &str) -> Running {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let state = dir.join("state");
    // New state refuses what was signed before it, give or take a clock.
    let now = OffsetDateTime::now_utc() - time::Duration::minutes(1);
    let mut store = Store::open(&state, uid, now).unwrap();
    let mut desk = |environment| Desk::open(&state, uid, environment, &mut store, now).unwrap();
    let mut simulation = desk(Environment::Simulation);
    // Half a minute in real life, between two requests of a person.
    simulation.timing.release_gap = Duration::from_secs(1);
    let production = desk(Environment::Production);
    let keys = PinnedKeys::parse(keys.as_bytes());
    simulation.check_signers(&mut store.simulation, keys.as_ref(), now);
    let credentials = Credentials::new("k".into(), "s".into(), "p".into()).unwrap();
    let environment = jarvis_weex::Environment::Simulation;
    let limit = Duration::from_secs(5);
    let client = Client::loopback(environment, credentials, port, limit).unwrap();
    let broker = Arc::new(Broker {
        store: Mutex::new(store),
        keys,
        clients: Clients {
            simulation: Some(client),
            production: None,
            present: PerEnvironment {
                simulation: true,
                production: false,
            },
        },
        live_enabled: false,
        core_uid: uid,
        simulation,
        production,
        requests: Default::default(),
    });
    let listener = server::bind(&dir.join("broker.sock")).unwrap();
    let (stop, stopped) = oneshot::channel();
    let serving = server::serve(listener, broker.clone(), async {
        let _ = stopped.await;
    });
    Running {
        broker,
        stop,
        served: tokio::spawn(serving),
    }
}

const BROKER_PROCESS: &str = "JARVIS_TEST_COPIER_BROKER";

/// Not a test: the broker as a process of its own, for a scenario that kills
/// it. Without the variable, so in every normal run, it does nothing.
#[tokio::test]
#[ignore = "started by another test"]
async fn e2e_broker_process() {
    let Ok(text) = std::env::var(BROKER_PROCESS) else {
        return;
    };
    let (dir, port, keys): (PathBuf, u16, String) = serde_json::from_str(&text).unwrap();
    let running = start_broker(&dir, port, &keys);
    running.served.await.unwrap().unwrap();
}

/// Core's workers on a runtime of their own, so that they can stop at once.
struct Workers(Option<tokio::runtime::Runtime>);

impl Workers {
    fn start(start: impl FnOnce()) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let entered = runtime.enter();
        start();
        drop(entered);
        Self(Some(runtime))
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.0.take().unwrap().shutdown_background();
    }
}

/// Both sides, with the channel followed, a mandate, and trading resumed.
struct Both {
    rig: Rig,
    fake: Arc<Mutex<Fake>>,
    wire: Arc<Mutex<Wire>>,
    running: Mutex<Option<Running>>,
    workers: Cell<Option<Workers>>,
    port: u16,
    keys: String,
    /// Of the last message.
    posted_at: Cell<i64>,
    step: Cell<&'static str>,
}

/// Run a scenario. When it fails, say where, and what both sides did.
async fn with_both(
    limits: worker::Limits,
    scenario: impl AsyncFnOnce(&Both),
) -> Result<(), Box<dyn std::error::Error>> {
    let both = Both::new().await?;
    let steps = async {
        both.make_ready(limits).await;
        scenario(&both).await;
        both.step("nothing for production, and nothing unprotected");
        let environments = both.wire().environments.clone();
        assert!(environments.iter().all(|e| e == "simulation"));
        assert!(!both.fake().unprotected);
    };
    if let Err(failure) = AssertUnwindSafe(steps).catch_unwind().await {
        both.explain().await;
        resume_unwind(failure);
    }
    Ok(())
}

impl Both {
    async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let fake = Arc::new(Mutex::new(Fake::usual()));
        let port = fake::serve(fake.clone()).await;

        let dir = tempfile::tempdir()?;
        let (socket, broker) = (
            dir.path().join("relay.sock"),
            dir.path().join("broker.sock"),
        );
        let listener = UnixListener::bind(&socket)?;
        let wire = Arc::new(Mutex::new(Wire::default()));
        let keep = wire.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(pass_on(keep.clone(), stream, broker.clone()));
            }
        });
        // SAFETY: geteuid has no preconditions.
        let client = BrokerClient::new(socket, unsafe { libc::geteuid() });

        let mut document = config("BTCUSDT");
        let patterns = document["template"]["entry_patterns"].as_array_mut();
        patterns.unwrap().push(
            "(?P<side>buy|sell) (?P<instrument>gold) (?P<entry_low>[0-9.]+)-(?P<entry_high>[0-9.]+) \
             sl (?P<sl>[0-9.]+) tp (?P<tp1>[0-9.]+)(?: / (?P<tp2>[0-9.]+))?"
                .into(),
        );
        let rig = Rig::with(dir, client, Shared::default(), document).await?;
        let state = rig._dir.path().join("state");
        std::fs::DirBuilder::new().mode(0o700).create(state)?;
        let keys = format!(
            "{} {}\n",
            rig.me["device_id"].as_str().unwrap(),
            hex::encode(rig.signing.verifying_key().to_bytes())
        );
        Ok(Self {
            running: Mutex::new(Some(start_broker(rig._dir.path(), port, &keys))),
            workers: Cell::new(None),
            rig,
            fake,
            wire,
            port,
            keys,
            posted_at: Cell::new(0),
            step: Cell::new("new"),
        })
    }

    async fn make_ready(&self, limits: worker::Limits) {
        self.step("the owner signs a mandate and lifts the halt");
        let (status, set) = self.sign_mandate(CopierEnvironment::Simulation).await;
        assert_eq!(status, StatusCode::OK, "{set}");
        self.resume().await;
        self.rig.follow_channel().await;
        let start = || drop(self.rig.start(limits));
        self.workers.set(Some(Workers::start(start)));
        // A reader that starts may have missed something, and the owner hears
        // that when there is a trade by then.
        eventually("the reader has started", || async {
            let cursor = store::cursor(&self.rig.db).await.unwrap()?;
            let quiet = cursor.last_gap_at + time::Duration::seconds(1);
            (OffsetDateTime::now_utc() > quiet).then_some(())
        })
        .await;
    }

    /// Sign the default limits. The trades here close at the entry price, a
    /// small loss each, so several losses in a row are no reason to wait.
    async fn sign_mandate(&self, environment: CopierEnvironment) -> (StatusCode, Value) {
        let route = match environment {
            CopierEnvironment::Simulation => "/mandates/dc-11/simulation",
            CopierEnvironment::Production => "/mandates/dc-11/production",
        };
        let (status, seen) = self.rig.call(("GET", route), None).await;
        assert_eq!(status, StatusCode::OK, "{seen}");
        let expires = clock_ms() + 86_400_000;
        let limits =
            Mandate::with_defaults(Environment::Simulation, expires, vec!["BTCUSDT".into()]);
        let mut limits = serde_json::to_value(limits).unwrap();
        limits["environment"] = json!(environment);
        limits["cooldown_after_losses"] = json!(50);
        let signed = self.rig.signed(MandateOperation {
            strategy_id: "dc-11".into(),
            mandate: serde_json::from_value(limits).unwrap(),
            expected_state_sha256: seen["mandate_sha256"].as_str().unwrap().into(),
        });
        self.rig.call(("POST", "/mandates"), Some(signed)).await
    }

    async fn resume(&self) {
        let seen = self.account().await;
        let signed = self.rig.signed(ResumeOperation {
            environment: CopierEnvironment::Simulation,
            expected_state_sha256: seen["halt_sha256"].as_str().unwrap().into(),
        });
        let (status, resumed) = self.rig.call(("POST", "/resume"), Some(signed)).await;
        assert_eq!(status, StatusCode::OK, "{resumed}");
        assert_eq!(resumed["simulation"]["halted"], false, "{resumed}");
    }

    fn step(&self, step: &'static str) {
        self.step.set(step);
    }

    fn fake(&self) -> std::sync::MutexGuard<'_, Fake> {
        self.fake.lock().unwrap()
    }

    fn wire(&self) -> std::sync::MutexGuard<'_, Wire> {
        self.wire.lock().unwrap()
    }

    async fn restart_broker(&self) {
        self.restart_broker_after(|_| {}).await;
    }

    /// `change` gets the broker's state directory while it is stopped.
    async fn restart_broker_after(&self, change: impl FnOnce(&Path)) {
        self.stop_broker().await;
        change(&self.rig._dir.path().join("state"));
        self.run_broker();
    }

    fn run_broker(&self) {
        let running = start_broker(self.rig._dir.path(), self.port, &self.keys);
        *self.running.lock().unwrap() = Some(running);
    }

    async fn stop_broker(&self) {
        let Running {
            broker,
            stop,
            served,
        } = self.running.lock().unwrap().take().unwrap();
        stop.send(()).unwrap();
        served.await.unwrap().unwrap();
        drop(broker);
    }

    /// The broker as a process that can be killed, instead of the one here.
    async fn run_broker_process(&self) -> tokio::process::Child {
        self.stop_broker().await;
        let dir = self.rig._dir.path();
        let settings = serde_json::to_string(&(dir, self.port, &self.keys)).unwrap();
        let this = std::env::current_exe().unwrap();
        let child = tokio::process::Command::new(this)
            .args(["--ignored", "--exact", "--nocapture"])
            .arg("copier::worker::e2e::e2e_broker_process")
            .env(BROKER_PROCESS, settings)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        eventually("the broker process listens", || async {
            UnixStream::connect(dir.join("broker.sock")).await.ok()
        })
        .await;
        child
    }

    /// Until the exchange has a new order in hand that it did not execute yet.
    /// That takes it 1.5 seconds.
    async fn sends_an_order(&self, id: u64) {
        let before = self.fake().slowed;
        self.fake().slow = Some("/order");
        self.say(id, ENTRY, None).await;
        eventually("an order is on its way", || async {
            (self.fake().slowed > before).then_some(())
        })
        .await;
        self.fake().slow = None;
    }

    /// The simulation account in Core's status.
    async fn account(&self) -> Value {
        let (status, all) = self.rig.call(("GET", "/status"), None).await;
        assert_eq!(status, StatusCode::OK, "{all}");
        all["simulation"].clone()
    }

    /// As root asks it on the Home Node; a test cannot connect as root.
    async fn release(&self, id: u64, confirm: Value) -> Value {
        let request = json!({"kind": "release", "request": {
            "environment": "simulation", "strategy_id": "dc-11", "message_id": id.to_string(),
            "symbol": "BTCUSDT", "side": "LONG", "stated": false, "confirm": confirm,
        }});
        let request: BrokerRequest = serde_json::from_value(request).unwrap();
        let broker = self
            .running
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .broker
            .clone();
        let task = tokio::task::spawn_blocking(move || {
            server::execute(&broker, request, OffsetDateTime::now_utc())
        });
        let reply: Value = serde_json::from_slice(&task.await.unwrap().unwrap()).unwrap();
        reply["ok"].clone()
    }

    /// The trade of a message, from the broker's ledger.
    fn trade(&self, id: u64) -> Option<TradeStatus> {
        let running = self.running.lock().unwrap();
        let ledger = running.as_ref()?.broker.simulation.ledger();
        let trades = ledger.ledger().trades.iter();
        let mut of = trades.filter(|trade| trade.message_id.as_str() == id.to_string());
        of.next_back().map(|trade| trade.status())
    }

    /// A message in the channel. The times have whole seconds, and every one
    /// here is later than the one before.
    async fn say(&self, id: u64, text: &str, reply_to: Option<u64>) {
        let now = || OffsetDateTime::now_utc().unix_timestamp();
        eventually("a later second", || async {
            (now() > self.posted_at.get()).then_some(())
        })
        .await;
        self.posted_at.set(now());
        self.rig.say(id, text, reply_to);
    }

    /// The entry orders that reached the exchange, filled or not.
    fn entry_orders(&self) -> Vec<Value> {
        let fake = self.fake();
        let entries = fake.orders.iter().filter(|o| o["reduceOnly"].is_null());
        entries.cloned().collect()
    }

    /// The orders that sold part of the position.
    fn partial_closes(&self) -> usize {
        let closes = |call: &&String| *call == "POST order";
        let all = self.fake().log.iter().filter(closes).count();
        all - self.entry_orders().len()
    }

    fn position(&self) -> Decimal {
        self.fake().positions.iter().map(|p| p.2).sum()
    }

    /// The trade is open, filled, and its whole position has a stop-loss.
    async fn is_covered(&self, id: u64) {
        self.has_stop(id).await;
        eventually(&format!("{id} has no order that waits"), || async {
            (!self.trade(id)?.entries_resting).then_some(())
        })
        .await;
    }

    /// The same, while the rest of the entry may still wait.
    async fn has_stop(&self, id: u64) {
        eventually(&format!("{id} is open and covered"), || async {
            let trade = self.trade(id)?;
            let size = self.position();
            let covered: Decimal = self.fake().stops().iter().map(|(_, size)| size).sum();
            let complete = trade.phase == TradePhase::Open
                && trade.protected
                && trade.remaining == size
                && size > Decimal::ZERO
                && covered >= size;
            complete.then_some(())
        })
        .await;
    }

    async fn is_closed(&self, id: u64) {
        within(60, &format!("{id} is closed"), || async {
            let closed = self.trade(id)?.phase == TradePhase::Closed;
            // The next trade needs the contract without any order of this one.
            let fake = self.fake();
            (closed && fake.positions.is_empty() && fake.algos.is_empty()).then_some(())
        })
        .await;
    }

    /// Close the trade of `entry` with a reply, message `entry + 1`.
    async fn close(&self, entry: u64) {
        let id = entry + 1;
        self.say(id, "close all", Some(entry)).await;
        self.rig.ends(&id.to_string(), "applied").await;
        self.is_closed(entry).await;
    }

    async fn is_lost(&self) {
        eventually("an answer is lost", || async {
            self.wire().down.then_some(())
        })
        .await
    }

    /// Until Core's reader has had everything that was said.
    async fn is_read(&self, said: impl Future<Output = ()>) {
        let seq = || async { store::cursor(&self.rig.db).await.unwrap().unwrap().seq };
        let before = seq().await;
        said.await;
        eventually("the message is read", || async {
            (seq().await > before).then_some(())
        })
        .await;
    }

    /// Without a reply nothing is linked to a message from before the channel
    /// was followed.
    async fn is_followed(&self) {
        within(30, "the channel is followed", || async {
            let (gap, now) = (self.gaps().await.pop()?, OffsetDateTime::now_utc());
            (now > gap.at + time::Duration::seconds(6)).then_some(())
        })
        .await;
    }

    async fn gaps(&self) -> Vec<store::Gap> {
        let gaps = self
            .rig
            .db
            .query("SELECT instance_id, seq, at FROM copier_gaps");
        gaps.await.unwrap().check().unwrap().take_serde(0).unwrap()
    }

    /// The owner heard each of these once, and nothing else.
    fn owner_heard(&self, texts: &[&str]) {
        let pushes = self.rig.pushes.lock().unwrap().clone();
        let heard: Vec<&str> = pushes.iter().filter_map(|p| p.lines().last()).collect();
        let same = heard.len() == texts.len()
            && texts
                .iter()
                .all(|text| heard.iter().any(|push| push.contains(text)));
        assert!(same, "the owner heard {heard:#?}");
    }

    async fn explain(&self) {
        let list = |title: &str, lines: Vec<String>| {
            eprintln!("-- {title}");
            for line in lines {
                eprintln!("   {line}");
            }
        };
        eprintln!("==== failed at: {}", self.step.get());
        list("asked of the broker", self.wire().asked.clone());
        let cursor = store::cursor(&self.rig.db).await;
        list(
            "the reader",
            vec![format!("{cursor:?}"), format!("{:?}", self.gaps().await)],
        );
        for (table, fields) in [
            ("copier_dispatches", "result, reason"),
            ("copier_followups", "target_message_id, result, reason"),
        ] {
            let query = format!("SELECT record::id(id) AS id, {fields} FROM {table}");
            let rows = async {
                let rows = self.rig.db.query(query).await?.check()?.take_serde(0)?;
                Ok::<Vec<Value>, surrealdb::Error>(rows)
            };
            let rows = match rows.await {
                Ok(rows) => rows.iter().map(Value::to_string).collect(),
                Err(error) => vec![error.to_string()],
            };
            list(table, rows);
        }
        if let Some(running) = self.running.lock().unwrap().as_ref() {
            let ledger = running.broker.simulation.ledger();
            let trades = ledger.ledger().trades.iter().map(|trade| trade.status());
            let trades = trades.map(|trade| serde_json::to_string(&trade).unwrap());
            list("the broker's ledger", trades.collect());
        }
        let fake = self.fake();
        list("calls that change something", fake.log.clone());
        let lines = |orders: &[Value]| orders.iter().map(Value::to_string).collect();
        list("orders", lines(&fake.orders));
        list("conditional orders", lines(&fake.algos));
        let positions = fake.positions.iter().map(|p| format!("{p:?}"));
        list("positions", positions.collect());
        list("pushes", self.rig.pushes.lock().unwrap().clone());
    }
}

/// The owner hears soon that something is not confirmed.
const SOON: worker::Limits = worker::Limits {
    unconfirmed: Duration::from_secs(3),
    ..LATER
};

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_a_signal_opens_one_trade() -> Result<(), Box<dyn std::error::Error>> {
    with_both(LATER, async |both: &Both| {
        let rig = &both.rig;
        let accepted = async |id: u64, orders: usize| {
            rig.becomes(&id.to_string(), "accepted", "").await;
            both.is_covered(id).await;
            assert_eq!(both.entry_orders().len(), orders);
        };

        both.step("a signal opens one trade");
        both.say(401, ENTRY, None).await;
        accepted(401, 1).await;
        let trade = both.trade(401).unwrap();
        assert_eq!((trade.stop_loss, trade.entry), (d("49000"), d("50000")));
        both.close(401).await;

        both.step("the broker's answer is lost");
        both.wire().lose = Some("open");
        both.say(411, ENTRY, None).await;
        both.is_lost().await;
        both.wire().down = false;
        accepted(411, 2).await;
        both.close(411).await;

        both.step("the request is lost");
        both.wire().down = true;
        both.say(421, ENTRY, None).await;
        rig.becomes("421", "outcome_unknown", "").await;
        assert_eq!(both.entry_orders().len(), 2);
        both.wire().down = false;
        accepted(421, 3).await;
        both.close(421).await;

        both.step("the exchange's answer is lost");
        both.fake().place.push_back(Place::LoseReply);
        both.say(431, ENTRY, None).await;
        accepted(431, 4).await;
        both.close(431).await;

        both.step("the broker restarts after its answer is lost");
        both.wire().lose = Some("open");
        both.say(441, ENTRY, None).await;
        both.is_lost().await;
        both.restart_broker().await;
        both.wire().down = false;
        accepted(441, 5).await;
        both.close(441).await;

        both.step("a signal is edited, and another deleted, before they are sent");
        both.wire().down = true;
        both.say(451, REFUSED, None).await;
        rig.becomes("451", "outcome_unknown", "").await;
        both.say(453, ENTRY, None).await;
        rig.becomes("453", "pending", "").await;
        both.say(455, ENTRY, None).await;
        rig.becomes("455", "pending", "").await;
        let edited = rig.edit(453, "buy gold sl 49200 tp 51000", None);
        rig.becomes("453", "skipped", "superseded").await;
        rig.delete(455);
        rig.becomes("455", "skipped", "deleted").await;
        both.wire().down = false;
        rig.becomes(&edited, "accepted", "").await;
        both.is_covered(453).await;
        assert_eq!(rig.row("451").await.unwrap().0, "rejected");
        let orders = both.entry_orders();
        assert_eq!((orders.len(), &orders[5]["sl"]), (6, &json!("49200")));

        both.step("the signal is edited, and then deleted, after it was sent");
        let edited = rig.edit(453, "buy gold sl 49400 tp 51000", None);
        rig.ends(&edited, "applied").await;
        both.is_covered(453).await;
        let stops = both.fake().stops();
        assert!(stops.iter().all(|(trigger, _)| *trigger == d("49400")));
        rig.delete(453);
        rig.ends("453-d", "applied").await;
        both.is_covered(453).await;
        assert_eq!(both.fake().stops(), stops);
        both.close(453).await;
        assert_eq!(both.entry_orders().len(), 6);

        both.step("a signal is deleted while its orders wait");
        both.say(461, RESTING, None).await;
        rig.becomes("461", "accepted", "").await;
        assert!(both.trade(461).unwrap().entries_resting);
        rig.delete(461);
        rig.ends("461-d", "applied").await;
        both.is_closed(461).await;
        let orders = both.entry_orders();
        assert!(orders[6..].iter().all(|o| o["status"] == "CANCELED"));

        both.step("the stop-loss of a signal is edited while its orders wait");
        both.say(471, RESTING, None).await;
        rig.becomes("471", "accepted", "").await;
        let count = both.entry_orders().len();
        let edited = rig.edit(471, "buy gold 49800-49900 sl 49200 tp 51000", None);
        rig.ends(&edited, "applied").await;
        rig.is_told(STOP_CHANGED).await;
        both.is_closed(471).await;
        let again = rig.edit(471, "buy gold 49800-49900 sl 49300 tp 51000", None);
        both.is_read(both.say(472, "sl 49400", Some(471))).await;
        // By Core or by the broker.
        eventually("472 has ended", || async {
            let ended = rig.followup("472").await?;
            ended.ends_with("no_open_trade").then_some(())
        })
        .await;
        assert_eq!(rig.row(&again).await, None);
        let orders = both.entry_orders();
        assert_eq!(orders.len(), count);
        assert!(orders[6..].iter().all(|o| o["status"] == "CANCELED"));
        both.owner_heard(&[STOP_CHANGED]);
    })
    .await
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_follow_ups_are_carried_out_once() -> Result<(), Box<dyn std::error::Error>> {
    with_both(LATER, async |both: &Both| {
        const EDIT: &str = "The edit was not followed";
        const UNCONFIRMED: &str = "It is not confirmed that an instruction";
        let rig = &both.rig;
        let opens = async |id: u64| {
            both.fake().price = d("50000");
            both.say(id, ENTRY, None).await;
            rig.becomes(&id.to_string(), "accepted", "").await;
            both.is_covered(id).await;
            // Otherwise a stop at the entry would trigger at once.
            both.fake().price = d("50500");
            both.position()
        };
        let moved = async |id: u64| {
            eventually("the stop is at the entry", || async {
                let stops = both.fake().stops();
                let all = stops.iter().all(|(trigger, _)| *trigger >= d("50000"));
                (all && both.trade(id)?.moving_stop_to.is_none()).then_some(())
            })
            .await;
            both.is_covered(id).await;
        };
        let halved = async |id: u64, size: Decimal| {
            both.is_covered(id).await;
            let left = both.position() / size;
            assert!(left > d("0.49") && left < d("0.51"), "{left} is left");
        };

        both.step("stop to entry as a reply");
        both.is_followed().await;
        let size = opens(501).await;
        both.say(502, "sl to entry", Some(501)).await;
        rig.ends("502", "applied").await;
        moved(501).await;

        both.step("a partial close without a reply");
        both.say(503, "close 50%", None).await;
        rig.ends("503", "applied").await;
        halved(501, size).await;
        // The outcome is known, so Core does not ask again.
        let edited = rig.edit(503, "close 50%", None);
        rig.ends(&edited, "skipped already_sent").await;
        assert_eq!(both.partial_closes(), 1);

        both.step("close all as a reply");
        both.say(504, "close all", Some(501)).await;
        rig.ends("504", "applied").await;
        both.is_closed(501).await;

        both.step("stop to entry without a reply");
        let size = opens(511).await;
        both.say(512, "sl to entry", None).await;
        rig.ends("512", "applied").await;
        moved(511).await;

        both.step("a partial close as a reply is edited while its answer is lost");
        both.wire().lose = Some("followup");
        both.say(513, "close 50%", Some(511)).await;
        both.is_lost().await;
        let edited = rig.edit(513, "close 30%", Some(511));
        rig.ends(&edited, "pending").await;
        both.wire().down = false;
        rig.ends("513", "handled").await;
        // The broker knows it under the id of the message.
        rig.ends(&edited, "duplicate").await;
        rig.is_told(EDIT).await;
        rig.is_told(UNCONFIRMED).await;
        halved(511, size).await;
        assert_eq!(both.partial_closes(), 2);

        both.step("close all without a reply");
        both.say(514, "close all", None).await;
        rig.ends("514", "applied").await;
        both.is_closed(511).await;
        assert_eq!(both.entry_orders().len(), 2);
        both.owner_heard(&[EDIT, UNCONFIRMED]);
    })
    .await
}

/// What the filled orders of the exchange brought in, less the fee that it
/// takes of every one.
fn result_of(orders: &[Value]) -> Decimal {
    let of = |order: &Value, key: &str| d(order[key].as_str().unwrap());
    let worth = orders.iter().map(|order| {
        let amount = of(order, "executedQty") * of(order, "avgPrice");
        let signed = if order["side"] == "SELL" {
            amount
        } else {
            -amount
        };
        signed - amount * d("0.0006")
    });
    worth.sum()
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_a_trade_that_the_exchange_ends() -> Result<(), Box<dyn std::error::Error>> {
    with_both(LATER, async |both: &Both| {
        const CANCELLED: &str = "An entry was edited into a cancellation";
        let rig = &both.rig;

        both.step("an entry that waits is edited into a cancel");
        both.say(1001, RESTING, None).await;
        rig.becomes("1001", "accepted", "").await;
        assert!(both.trade(1001).unwrap().entries_resting);
        let edited = rig.edit(1001, "cancel", None);
        rig.ends(&edited, "applied").await;
        both.is_closed(1001).await;
        let orders = both.entry_orders();
        assert!(!orders.is_empty() && orders.iter().all(|o| o["status"] == "CANCELED"));
        rig.is_told(CANCELLED).await;

        both.step("an entry waits, without a position");
        let before = both.fake().orders.len();
        both.say(1011, TWO_TARGETS, None).await;
        rig.becomes("1011", "accepted", "").await;
        assert!(both.trade(1011).unwrap().entries_resting);
        assert_eq!(both.position(), Decimal::ZERO);
        let waiting: Vec<(usize, Value)> = {
            let fake = both.fake();
            let orders = fake.orders.iter().cloned().enumerate().skip(before);
            orders.collect()
        };
        assert!(!waiting.is_empty() && waiting.iter().all(|(_, o)| o["status"] == "NEW"));

        both.step("the entry fills in parts, and each part has a stop-loss");
        for (i, order) in waiting {
            let whole = d(order["origQty"].as_str().unwrap());
            let part = (whole / d("2")).round_dp(4);
            for quantity in [part, whole - part] {
                {
                    let mut fake = both.fake();
                    fake.price = d(order["price"].as_str().unwrap());
                    fake.fill_order(i, quantity);
                }
                both.has_stop(1011).await;
            }
        }
        both.is_covered(1011).await;
        let size = both.position();
        // Each order of the entry has its own.
        eventually("both targets are set for all of it", || async {
            let fake = both.fake();
            let set = |price: &str| -> Decimal {
                let targets = fake.algos.iter();
                let targets = targets.filter(|o| o["orderType"] == "TAKE_PROFIT_MARKET");
                targets
                    .filter(|o| o["triggerPrice"] == price)
                    .map(|o| d(o["quantity"].as_str().unwrap()))
                    .sum()
            };
            let (first, second) = (set("51000"), set("52000"));
            let all = !first.is_zero() && !second.is_zero() && first + second == size;
            all.then_some(())
        })
        .await;

        both.step("the first target is hit, and the stop-loss moves to the entry");
        {
            let mut fake = both.fake();
            while fake.algos.iter().any(|o| o["triggerPrice"] == "51000") {
                // Below it again, for the next order with this target.
                fake.price = d("50000");
                fake.hit_take_profit();
            }
        }
        let sold = size - both.position();
        assert!(sold > Decimal::ZERO && sold < size, "{sold} of {size}");
        let entry = both.trade(1011).unwrap().entry;
        eventually("the stop is at the entry", || async {
            let trade = both.trade(1011)?;
            let stops = both.fake().stops();
            let at_entry = |price: Decimal| (price - entry).abs() <= d("0.1");
            let moved = at_entry(trade.stop_loss)
                && trade.moving_stop_to.is_none()
                && stops.iter().all(|(trigger, _)| at_entry(*trigger));
            moved.then_some(())
        })
        .await;
        both.is_covered(1011).await;

        both.step("the stop-loss ends the trade, and nobody asked for it");
        {
            let mut fake = both.fake();
            let (stop, _) = fake.stops()[0];
            fake.algos.retain(|o| o["orderType"] != "STOP_MARKET");
            fake.price = stop;
            let position = fake.positions[0].0;
            fake.exit(position, stop);
        }
        both.is_closed(1011).await;
        let expected = result_of(&both.fake().orders[before..]);
        assert!(expected > Decimal::ZERO, "{expected}");
        let account = both.account().await;
        let trades = account["trades"].as_array().unwrap();
        let shown = trades.iter().find(|t| t["message_id"] == "1011").unwrap();
        assert_eq!(shown["phase"], "closed", "{shown}");
        assert!(shown["closed_at_ms"].is_u64(), "{shown}");
        for result in [&shown["realized_pnl"], &account["account"]["pnl_24h"]] {
            let off = d(result.as_str().unwrap()) - expected;
            assert!(off.abs() < d("0.0001"), "{result} instead of {expected}");
        }
        both.owner_heard(&[CANCELLED]);
    })
    .await
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_a_hard_stop_while_an_order_is_sent() -> Result<(), Box<dyn std::error::Error>> {
    with_both(LATER, async |both: &Both| {
        let rig = &both.rig;
        let found = async |id: u64, orders: usize| {
            rig.becomes(&id.to_string(), "accepted", "").await;
            both.is_covered(id).await;
            assert_eq!(both.entry_orders().len(), orders);
        };

        // The exchange still has the last order in hand.
        let not_yet = |orders: usize| assert_eq!(both.entry_orders().len(), orders, "too late");

        both.step("the broker is killed, and starts after the order was executed");
        let mut process = both.run_broker_process().await;
        both.sends_an_order(1101).await;
        process.kill().await.unwrap();
        not_yet(0);
        eventually("the order is executed", || async {
            (both.entry_orders().len() == 1).then_some(())
        })
        .await;
        both.run_broker();
        found(1101, 1).await;
        both.close(1101).await;

        both.step("the broker is killed, and starts before the order is executed");
        let mut process = both.run_broker_process().await;
        both.sends_an_order(1111).await;
        process.kill().await.unwrap();
        not_yet(1);
        both.run_broker();
        not_yet(1);
        found(1111, 2).await;
        both.close(1111).await;

        both.step("Core stops at once, and starts again");
        both.sends_an_order(1121).await;
        both.workers.set(None);
        not_yet(2);
        let dir = tempfile::tempdir().unwrap();
        let (_ingest, copier) = real_ingest(dir.path());
        let copier = Arc::new(copier);
        both.workers.set(Some(Workers::start(|| {
            let (db, broker, notifier) = (&rig.db, &rig.broker, &rig.notifier);
            worker::start(
                db.clone(),
                copier.clone(),
                broker.clone(),
                notifier.clone(),
                LATER,
            );
            reader::start(db.clone(), copier);
        })));
        found(1121, 3).await;
        // Also after a few passes of both sides.
        tokio::time::sleep(Duration::from_secs(12)).await;
        found(1121, 3).await;
    })
    .await
}

/// Until the exchange has cancelled every entry order.
async fn all_cancelled(both: &Both, id: u64) {
    within(60, "no entry rests", || async {
        let cancelled = |order: &Value| order["status"] == "CANCELED";
        let all = both.entry_orders().iter().all(cancelled);
        (all && !both.trade(id)?.entries_resting).then_some(())
    })
    .await;
}

/// A trade whose orders wait, while the exchange takes no cancel.
async fn rests(both: &Both, id: u64) {
    both.say(id, RESTING, None).await;
    both.rig.becomes(&id.to_string(), "accepted", "").await;
    let orders = both.entry_orders();
    assert!(!orders.is_empty() && orders.iter().all(|order| order["status"] == "NEW"));
    assert!(both.trade(id).unwrap().entries_resting);
    both.fake().broken_cancels = true;
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_a_stopped_channel_leaves_no_entry() -> Result<(), Box<dyn std::error::Error>> {
    with_both(SOON, async |both: &Both| {
        const STOP: &str = "A channel was stopped, but it is not confirmed";
        let rig = &both.rig;
        both.step("a channel is stopped with an entry that rests");
        rests(both, 601).await;
        let orders = both.entry_orders().len();
        let (status, stopped) = rig.stop().await;
        assert_eq!(status, StatusCode::OK, "{stopped}");
        assert_eq!(stopped["simulation"]["resting_entries_cancelled"], false);

        both.step("the exchange takes no cancel");
        rig.is_told(STOP).await;
        let stops = async || rig.call(("GET", "/status"), None).await.1["stops"].clone();
        assert_eq!(stops().await[0]["channel_id"], "11");
        assert_eq!(rig.approve().await.0, StatusCode::CONFLICT);

        both.step("the exchange takes the cancel");
        both.fake().broken_cancels = false;
        all_cancelled(both, 601).await;
        within(30, "the stop is confirmed", || async {
            (stops().await == json!([])).then_some(())
        })
        .await;
        both.is_closed(601).await;

        both.step("a signal after the stop");
        both.is_read(both.say(603, ENTRY, None)).await;
        assert_eq!(rig.row("603").await, None);
        assert_eq!(both.entry_orders().len(), orders);
        assert_eq!(rig.approve().await.0, StatusCode::OK);
        both.owner_heard(&[STOP]);
    })
    .await
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_the_owner_ends_a_trade_the_broker_lost() -> Result<(), Box<dyn std::error::Error>> {
    with_both(SOON, async |both: &Both| {
        const LOST: &str = "It is not known whether one or more entries were opened.";
        let rig = &both.rig;
        both.step("the broker loses its ledger after its answer was lost");
        both.wire().lose = Some("open");
        both.say(901, ENTRY, None).await;
        both.is_lost().await;
        both.restart_broker_after(|state| {
            std::fs::remove_file(state.join("ledger-simulation.json")).unwrap();
        })
        .await;
        both.wire().down = false;
        rig.is_told(LOST).await;
        assert_eq!(rig.row("901").await.unwrap().0, "outcome_unknown");

        both.step("its position is still there");
        let refused = both.release(901, Value::Null).await;
        assert_eq!(refused["refusals"], json!(["position_open", "order_open"]));

        both.step("the owner closed it on the exchange, and ends the trade");
        both.fake().positions.clear();
        both.fake().algos.clear();
        let offer = both.release(901, Value::Null).await;
        assert_eq!(offer["refusals"], json!([]), "{offer}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let done = both.release(901, offer["code"].clone()).await;
        assert_eq!(done["released"], true, "{done}");
        rig.becomes("901", "accepted", "").await;
        let trade = both.trade(901).unwrap();
        assert_eq!(trade.ended_by_owner, Some(ReleaseProof::SeenOnWeex));
        assert_eq!(both.entry_orders().len(), 1);
        both.owner_heard(&[LOST]);
    })
    .await
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_the_broker_loses_its_files() -> Result<(), Box<dyn std::error::Error>> {
    let limits = worker::Limits {
        compare: Duration::ZERO,
        ..LATER
    };
    with_both(limits, async |both: &Both| {
        const RESET: &str = "The copier was reset and is halted.";
        const GONE: &str = "The broker no longer knows one or more copied trades.";
        let rig = &both.rig;
        both.say(931, ENTRY, None).await;
        rig.becomes("931", "accepted", "").await;
        both.is_covered(931).await;
        let lose = |state: &Path, name: &str| std::fs::remove_file(state.join(name)).unwrap();

        both.step("the broker loses its state, and keeps its trades");
        both.restart_broker_after(|state| lose(state, "state-simulation.json"))
            .await;
        rig.is_told(RESET).await;
        both.is_covered(931).await;

        both.step("it loses its trades as well, like a first start");
        both.restart_broker_after(|state| {
            lose(state, "state-simulation.json");
            lose(state, "ledger-simulation.json");
        })
        .await;
        rig.is_told(GONE).await;
        rig.becomes("931", "gone_from_ledger", "").await;
        both.owner_heard(&[RESET, GONE]);
    })
    .await
}

const HALT: &str = "The copier was halted, but it is not confirmed";

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_a_halt_cancels_what_rests() -> Result<(), Box<dyn std::error::Error>> {
    with_both(SOON, async |both: &Both| {
        let rig = &both.rig;
        both.step("a halt while an entry rests");
        rests(both, 701).await;
        let orders = both.entry_orders().len();
        let halt = Some(json!({"flatten": false}));
        let (status, halted) = rig.call(("POST", "/halt"), halt).await;
        assert_eq!(status, StatusCode::OK, "{halted}");
        for environment in ["simulation", "production"] {
            assert_eq!(halted[environment]["halted"], true);
        }

        both.step("the exchange takes no cancel");
        within(40, HALT, || async { (rig.told(HALT) > 0).then_some(()) }).await;
        both.step("the exchange takes the cancel");
        both.fake().broken_cancels = false;
        all_cancelled(both, 701).await;
        both.is_closed(701).await;

        both.step("a signal during the halt");
        both.say(703, ENTRY, None).await;
        rig.becomes("703", "rejected", "halted").await;
        assert_eq!(both.entry_orders().len(), orders);

        both.step("a signal after the owner lifted the halt");
        both.resume().await;
        both.say(705, ENTRY, None).await;
        rig.becomes("705", "accepted", "").await;
        both.is_covered(705).await;

        both.step("a halt leaves a position and its stop-loss");
        let (size, stops) = (both.position(), both.fake().stops());
        let halt = Some(json!({"flatten": false}));
        assert_eq!(rig.call(("POST", "/halt"), halt).await.0, StatusCode::OK);
        // Also after a few passes of the broker, one every 5 seconds.
        tokio::time::sleep(Duration::from_secs(12)).await;
        both.is_covered(705).await;
        assert_eq!((both.position(), both.fake().stops()), (size, stops));
        both.owner_heard(&[HALT]);
    })
    .await
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_a_halt_with_flatten_closes_the_position() -> Result<(), Box<dyn std::error::Error>> {
    with_both(SOON, async |both: &Both| {
        let rig = &both.rig;
        both.step("a halt with flatten, and the exchange does not close");
        both.say(801, ENTRY, None).await;
        rig.becomes("801", "accepted", "").await;
        both.is_covered(801).await;
        both.fake().ignore_close = true;
        let halt = Some(json!({"flatten": true}));
        let (status, halted) = rig.call(("POST", "/halt"), halt).await;
        assert_eq!(status, StatusCode::OK, "{halted}");
        assert_eq!(halted["simulation"]["flatten_pending"], true);
        // Both, before the exchange closes: how many closes fail until then is
        // otherwise up to the speed of the machine.
        for notice in [HALT, NOT_CLOSED] {
            within(60, notice, || async {
                (rig.told(notice) > 0).then_some(())
            })
            .await;
        }
        assert!(both.position() > Decimal::ZERO);

        both.step("the exchange closes");
        both.fake().ignore_close = false;
        both.is_closed(801).await;
        within(40, "the flatten is done", || async {
            let running = both.running.lock().unwrap();
            let state = running.as_ref()?.broker.store.lock().unwrap().halt_reply();
            (!state.simulation.flatten_pending).then_some(())
        })
        .await;
        assert_eq!(both.account().await["halted"], true);
        both.owner_heard(&[HALT, NOT_CLOSED]);
    })
    .await
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn e2e_production_is_refused_on_both_sides() -> Result<(), Box<dyn std::error::Error>> {
    with_both(LATER, async |both: &Both| {
        let rig = &both.rig;
        let request: OpenRequest = serde_json::from_value(json!({
            "strategy_id": "dc-11", "environment": "production", "message_id": "901",
            "posted_at_ms": clock_ms(), "edited_at_ms": null,
            "intent": {
                "instrument": "BTCUSDT", "side": "buy", "entry": "market", "sl": "49000",
                "tps": ["51000"],
            },
        }))
        .unwrap();

        both.step("Core sends no production request");
        let refused = BrokerFailure::Refused(BrokerError::EnvironmentNotEnabled);
        assert_eq!(rig.broker.open(&request).await.err(), Some(refused));

        both.step("the broker refuses one that comes from elsewhere");
        let socket = rig._dir.path().join("broker.sock");
        let mut stream = UnixStream::connect(socket).await.unwrap();
        let line = json!({"kind": "open", "request": request});
        let sent = stream.write_all(format!("{line}\n").as_bytes()).await;
        sent.unwrap();
        let mut answer = String::new();
        let mut stream = BufReader::new(stream);
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read_line(&mut answer));
        read.await.expect("the broker answers").unwrap();
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["error"]["code"], "environment_not_enabled");

        both.step("the broker refuses a production mandate that the owner signed");
        let (status, refused) = both.sign_mandate(CopierEnvironment::Production).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        let off = BrokerError::EnvironmentNotEnabled.to_string();
        assert!(refused.to_string().contains(&off), "{refused}");
        assert_eq!(both.fake().log, [""; 0]);
    })
    .await
}
