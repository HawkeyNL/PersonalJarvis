//! Order execution against a fake WEEX on loopback, through the real client.

use std::{fs, os::unix::fs::PermissionsExt};

use jarvis_signal_template::{EntryPrice, Intent, Side as SignalSide};
use jarvis_weex::Credentials;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{fake::*, *};
use crate::{
    creds::{self, Clients},
    ledger::{ledger_file, ENDED_BY_OWNER},
    server::{self, Broker},
    signed::tests::{device, mandate_grant, sign, NO_STATE},
    signed::ResumeGrant,
    state::record_sha256,
    BrokerRequest, ReleaseProof, ReleaseRefusal, ReleaseReply, ReleaseRequest, TradeReply,
};

// ---- rig ----

struct Rig {
    dir: tempfile::TempDir,
    fake: Arc<Mutex<Fake>>,
    store: Mutex<Store>,
    desk: Desk,
    client: Client,
}

const TIMING: Timing = Timing {
    poll: Duration::from_millis(5),
    stop_grace: Duration::from_millis(20),
    confirm: Duration::from_millis(60),
    unresolved: Duration::from_millis(400),
    gone: Duration::from_millis(200),
    tick: Duration::from_millis(10),
    max_tick: Duration::from_millis(20),
    balance: Duration::from_millis(50),
    release_stuck: Duration::from_millis(450),
    release_gap: Duration::from_millis(50),
    release_valid: Duration::from_millis(1_000),
    risk_limits: Duration::from_millis(1_000),
};

fn whole_now() -> OffsetDateTime {
    OffsetDateTime::now_utc().replace_nanosecond(0).unwrap()
}

fn load(dir: &Path) -> (Mutex<Store>, Desk) {
    let uid = unsafe { libc::geteuid() };
    let opened = whole_now() - time::Duration::minutes(1);
    let mut store = Store::open(dir, uid, opened).unwrap();
    let mut desk = Desk::open(dir, uid, Environment::Simulation, &mut store, opened).unwrap();
    desk.timing = TIMING;
    (Mutex::new(store), desk)
}

impl Rig {
    /// A running broker (resumed, mandate `alpha` set) and a fake exchange
    /// that behaves as documented.
    async fn new(change: impl FnOnce(&mut Mandate)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let fake = Arc::new(Mutex::new(Fake::usual()));
        let port = serve(fake.clone()).await;
        let credentials = Credentials::new("k".into(), "s".into(), "p".into()).unwrap();
        let client = Client::loopback(
            jarvis_weex::Environment::Simulation,
            credentials,
            port,
            Duration::from_secs(2),
        )
        .unwrap();
        let (store, desk) = load(dir.path());
        let rig = Self {
            dir,
            fake,
            store,
            desk,
            client,
        };
        let expires = clock_ms() + 86_400_000;
        let mut grant = mandate_grant("alpha", Environment::Simulation, expires, NO_STATE);
        change(&mut grant.mandate);
        let (key, device_id, keys) = device();
        let signed = sign(&key, device_id, grant, whole_now());
        lock(&rig.store)
            .simulation
            .set_mandate(&signed, Some(&keys), false, whole_now())
            .unwrap();
        rig.resume().unwrap();
        assert!(rig.trader().pass().await);
        rig
    }

    fn resume(&self) -> Result<crate::HaltState, BrokerError> {
        let (key, device_id, keys) = device();
        let mut store = lock(&self.store);
        let grant = ResumeGrant {
            environment: Environment::Simulation,
            expected_state_sha256: hex::encode(store.simulation.state().halt_sha256()),
        };
        let signed = sign(&key, device_id, grant, whole_now());
        store.simulation.resume(&signed, Some(&keys), whole_now())
    }

    fn halt(&self, flatten: bool) {
        lock(&self.store)
            .simulation
            .halt(flatten, OffsetDateTime::now_utc());
    }

    fn trader(&self) -> Trader<'_> {
        Trader {
            store: &self.store,
            desk: &self.desk,
            client: &self.client,
        }
    }

    fn fake(&self) -> MutexGuard<'_, Fake> {
        self.fake.lock().unwrap()
    }

    fn count(&self, call: &str) -> usize {
        self.fake()
            .log
            .iter()
            .filter(|entry| *entry == call)
            .count()
    }

    async fn open(&self, request: &OpenRequest) -> Result<OpenReply, BrokerError> {
        self.trader().open(request).await
    }

    async fn accepted(&self, request: &OpenRequest) -> crate::TradeStatus {
        match self.open(request).await {
            Ok(OpenReply::Accepted { trade }) => *trade,
            other => panic!("{other:?}"),
        }
    }

    async fn rejected(&self, request: &OpenRequest) -> Reject {
        match self.open(request).await {
            Ok(OpenReply::Rejected { reason }) => reason,
            other => panic!("{other:?}"),
        }
    }

    fn trade(&self) -> CopiedTrade {
        self.desk.ledger().ledger().trades.last().unwrap().clone()
    }

    fn enabled(&self) -> bool {
        self.trader().mandate(&strategy()).is_some()
    }

    fn disabled_reason(&self) -> Option<AutoDisable> {
        self.desk
            .ledger()
            .ledger()
            .disabled
            .get(&strategy())
            .copied()
    }

    async fn follow(&self, request: &FollowupRequest) -> Result<FollowupReply, BrokerError> {
        self.trader().followup(request).await
    }

    /// The follow-up is applied; returns what was left out.
    async fn applied(&self, request: &FollowupRequest) -> Vec<(Action, SkipReason)> {
        match self.follow(request).await {
            Ok(FollowupReply::Applied { skipped, .. }) => {
                skipped.iter().map(|s| (s.action, s.reason)).collect()
            }
            other => panic!("{other:?}"),
        }
    }

    async fn passes(&self, n: usize) {
        for _ in 0..n {
            self.trader().pass().await;
            tokio::time::sleep(TIMING.tick).await;
        }
    }

    /// The open trade's whole position is covered by listed stops.
    fn assert_covered(&self) {
        self.assert_covered_while(TradePhase::Open);
    }

    fn assert_covered_while(&self, phase: TradePhase) {
        let (trade, fake) = (self.trade(), self.fake());
        let size: Decimal = fake.positions.iter().map(|p| p.2).sum();
        assert_eq!((trade.phase, trade.remaining), (phase, size));
        assert!(
            size > Decimal::ZERO && trade.status().protected,
            "{trade:?}"
        );
        assert_eq!(fake.stops_lost, 0);
        let stops = fake
            .algos
            .iter()
            .filter(|o| o["orderType"] == "STOP_MARKET" && o["side"] == "SELL");
        let covered: Decimal = stops.map(|o| d(o["quantity"].as_str().unwrap())).sum();
        assert!(covered >= size, "{covered} < {size}");
    }

    /// Passes until the trade is closed.
    async fn until_closed(&self) -> CopiedTrade {
        for _ in 0..200 {
            self.trader().pass().await;
            if !self.trade().is_open() {
                return self.trade();
            }
            tokio::time::sleep(TIMING.tick).await;
        }
        panic!("still open: {:?}", self.trade());
    }
}

fn strategy() -> StrategyId {
    StrategyId::try_from("alpha".to_string()).unwrap()
}

fn signal(message: &str, entry: EntryPrice) -> OpenRequest {
    OpenRequest {
        strategy_id: strategy(),
        environment: Environment::Simulation,
        message_id: message.to_string().try_into().unwrap(),
        posted_at_ms: clock_ms() - 1_000,
        edited_at_ms: None,
        intent: Intent {
            instrument: "BTCUSDT".into(),
            side: SignalSide::Buy,
            entry,
            sl: d("49000"),
            tps: vec![d("51000"), d("52000")],
        },
    }
}

fn market(message: &str) -> OpenRequest {
    signal(message, EntryPrice::Market)
}

/// An open trade as the ledger has it right after its order was accepted.
fn trade_of() -> CopiedTrade {
    let mut trade: CopiedTrade = serde_json::from_value(json!({
        "strategy_id": "alpha", "message_id": "1", "posted_at_ms": 1, "edited_at_ms": null,
        "opened_at_ms": 1, "symbol": "BTCUSDT", "side": "LONG",
        "strategy": mandate_grant("alpha", Environment::Simulation, 1, NO_STATE).mandate.strategy,
        "stop_loss": "49000", "tps": [], "risk": "1", "taker_fee": "0", "phase": "open",
        "legs": [], "position_id": null, "remaining": "0", "own_qty": "0",
        "fill_since_ms": null, "held_qty": "0", "absent_since_ms": null,
        "excess_since_ms": null, "foreign": false, "protected_qty": "0", "stop_attempts": 0,
        "close_attempts": 0, "tp_planned_qty": "0", "take_profits": [], "closed_at_ms": null,
        "realized_pnl": null, "issue": null,
    }))
    .unwrap();
    trade.legs.push(Leg {
        client_order_id: "jc1".into(),
        price: d("50000"),
        quantity: d("1"),
        immediate: true,
        state: LegState::Live,
        sent_at_ms: 1,
        created_ms: 0,
        final_since_ms: None,
        unread_since_ms: None,
        cancel_answered_ms: None,
        order_id: Some(1),
        filled: Decimal::ZERO,
        avg_price: None,
    });
    trade
}

/// Two resting limits just below the price.
fn range(message: &str) -> OpenRequest {
    let (low, high) = (d("49800"), d("49900"));
    signal(message, EntryPrice::Range { low, high })
}

/// A follow-up `id` on the trade opened from message 1.
fn followup(id: &str, link: Link, actions: &[Action]) -> FollowupRequest {
    FollowupRequest {
        strategy_id: strategy(),
        environment: Environment::Simulation,
        message_id: id.to_string().try_into().unwrap(),
        posted_at_ms: clock_ms(),
        target_message_id: "1".to_string().try_into().unwrap(),
        link,
        actions: actions.to_vec(),
    }
}

fn reply(id: &str, action: Action) -> FollowupRequest {
    followup(id, Link::Reply, &[action])
}

// ---- open ----

#[tokio::test]
async fn an_open_is_protected_and_never_placed_twice() {
    let rig = Rig::new(|_| {}).await;
    let request = market("1");
    let trade = rig.accepted(&request).await;
    assert_eq!(trade.phase, TradePhase::Open);
    assert!(trade.protected && !trade.reconciling && trade.issue.is_none());
    assert!(trade.filled > Decimal::ZERO && trade.remaining == trade.filled);
    // Margin and leverage come before the order; the stop came with it.
    assert_eq!(
        rig.fake().log,
        [
            "POST account/marginType",
            "POST account/leverage",
            "POST order",
            "TAKE_PROFIT",
            "TAKE_PROFIT"
        ]
    );
    assert_eq!(rig.fake().leverage, 5);

    // The same message again, also with other content.
    let mut again = request.clone();
    again.intent.side = SignalSide::Sell;
    for repeated in [&request, &again] {
        let reply = rig.open(repeated).await.unwrap();
        assert!(matches!(reply, OpenReply::Duplicate { .. }), "{reply:?}");
    }
    assert!(rig.trader().pass().await);
    assert_eq!(rig.count("POST order"), 1);
    assert_eq!(rig.count("TAKE_PROFIT"), 2);
    // Another message on the same symbol waits for this trade to close.
    assert_eq!(rig.open(&market("2")).await, Err(BrokerError::SymbolInUse));
}

#[tokio::test]
async fn unusable_signals_send_nothing() {
    let rig = Rig::new(|_| {}).await;
    let mut old = market("1");
    old.posted_at_ms = clock_ms() - 61_000;
    // An edit does not make an old message fresh.
    old.edited_at_ms = Some(clock_ms());
    assert_eq!(rig.rejected(&old).await, Reject::SignalTooOld);
    let mut future = market("1");
    future.posted_at_ms = clock_ms() + 60_000;
    assert_eq!(rig.rejected(&future).await, Reject::SignalFromFuture);
    let mut edited = market("1");
    edited.edited_at_ms = Some(edited.posted_at_ms - 1);
    assert_eq!(rig.open(&edited).await, Err(BrokerError::InvalidRequest));
    let mut other = market("1");
    other.intent.instrument = "ETHUSDT".into();
    assert_eq!(rig.rejected(&other).await, Reject::InstrumentNotAllowed);

    // A separator mix-up scales every level by 1000, up or down.
    for (scale, entry) in [("0.001", true), ("0.001", false), ("1000", true)] {
        let scale = d(scale);
        let mut scaled = market("1");
        if entry {
            scaled.intent.entry = EntryPrice::MarketAndLimit(d("49900") * scale);
        }
        scaled.intent.sl *= scale;
        scaled.intent.tps.iter_mut().for_each(|tp| *tp *= scale);
        rig.rejected(&scaled).await;
        // Scaling only the take-profits or only the limit is caught too.
        let mut tps = market("1");
        tps.intent.tps.iter_mut().for_each(|tp| *tp *= scale);
        assert_eq!(rig.rejected(&tps).await, Reject::TpDistance);
        let limit = signal("1", EntryPrice::Limit(d("49900") * scale));
        assert_eq!(rig.rejected(&limit).await, Reject::EntryDeviation);
    }

    for offset in [-10_000, 10_000] {
        rig.fake().clock_offset_ms = offset;
        assert_eq!(rig.open(&market("1")).await, Err(BrokerError::ClockSkew));
    }
    rig.fake().clock_offset_ms = 0;
    rig.fake().separated = "SEPARATED".into();
    assert_eq!(rig.open(&market("1")).await, Err(BrokerError::PositionMode));
    rig.fake().separated = "COMBINED".into();

    let mut unknown = market("1");
    unknown.strategy_id = StrategyId::try_from("beta".to_string()).unwrap();
    assert_eq!(rig.open(&unknown).await, Err(BrokerError::UnknownStrategy));
    rig.halt(false);
    assert_eq!(rig.rejected(&market("1")).await, Reject::Halted);
    rig.resume().unwrap();
    lock(&rig.store)
        .simulation
        .disable(&strategy(), OffsetDateTime::now_utc())
        .unwrap();
    assert_eq!(
        rig.open(&market("1")).await,
        Err(BrokerError::StrategyDisabled)
    );
    assert!(rig.fake().log.is_empty(), "{:?}", rig.fake().log);
    assert!(rig.desk.ledger().ledger().trades.is_empty());
}

#[tokio::test]
async fn a_symbol_the_owner_uses_is_left_alone() {
    let rig = Rig::new(|_| {}).await;
    for side in ["LONG", "SHORT"] {
        rig.fake().position("BTCUSDT", side, d("0.5"));
        assert_eq!(rig.open(&market("1")).await, Err(BrokerError::SymbolInUse));
        rig.fake().positions.clear();
    }
    rig.fake()
        .algo("BTCUSDT", "LONG", "owner", &json!("40000"), d("1"));
    assert_eq!(rig.open(&market("1")).await, Err(BrokerError::SymbolInUse));
    assert!(rig.fake().log.is_empty());
}

#[tokio::test]
async fn an_expired_mandate_places_nothing_and_cancels_resting_entries() {
    let rig = Rig::new(|mandate| mandate.expires_at_ms = clock_ms() + 700).await;
    let trade = rig.accepted(&range("1")).await;
    assert_eq!(rig.count("POST order"), 2);
    assert_eq!(trade.filled, Decimal::ZERO);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(rig.rejected(&market("2")).await, Reject::Expired);
    assert_eq!(rig.until_closed().await.realized_pnl, Some(Decimal::ZERO));
    assert!(!rig.fake().orders.iter().any(Fake::is_open));
}

// ---- protection ----

#[tokio::test]
async fn a_missing_stop_is_placed_for_the_filled_quantity() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().bracket = false;
    rig.fake().fill = d("0.4");
    let trade = rig.accepted(&market("1")).await;
    assert!(trade.protected, "{trade:?}");
    let planned = rig.trade().legs[0].quantity;
    assert!(trade.filled > Decimal::ZERO && trade.filled < planned);
    let fake = rig.fake();
    let stops: Vec<&Value> = fake
        .algos
        .iter()
        .filter(|o| o["triggerPrice"] == "49000")
        .collect();
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0]["quantity"], json!(trade.filled.to_string()));
    let targets: Decimal = fake
        .algos
        .iter()
        .filter(|o| o["triggerPrice"] != "49000")
        .map(|o| d(o["quantity"].as_str().unwrap()))
        .sum();
    assert!(targets > Decimal::ZERO && targets <= trade.filled);
}

#[tokio::test]
async fn without_a_stop_the_position_is_closed_and_the_strategy_disabled() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().bracket = false;
    rig.fake().reject_stops = true;
    rig.accepted(&market("1")).await;
    let trade = rig.until_closed().await;
    assert!(rig.fake().positions.is_empty());
    assert_eq!(rig.count("POST closePositions"), 1);
    assert_eq!(trade.issue, Some(TradeIssue::StopMissing));
    assert_eq!(rig.count("TAKE_PROFIT"), 0);
    assert!(!rig.enabled());
    assert_eq!(rig.disabled_reason(), Some(AutoDisable::StopFailed));
}

#[tokio::test]
async fn a_limit_that_fills_later_is_protected_by_the_watchdog() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().bracket = false;
    let trade = rig.accepted(&range("1")).await;
    assert_eq!((trade.filled, rig.count("STOP_LOSS")), (Decimal::ZERO, 0));
    // Partly filled: covered at once, take-profits wait for the rest.
    rig.fake().fill_order(0, d("0.01"));
    assert!(rig.trader().pass().await);
    assert_eq!(rig.trade().protected_qty, d("0.01"));
    assert_eq!(rig.count("TAKE_PROFIT"), 0);
    // The rest fills: only the difference gets another stop.
    let rest = rig.trade().legs[0].quantity - d("0.01");
    rig.fake().fill_order(0, rest);
    assert!(rig.trader().pass().await);
    assert_eq!(rig.count("STOP_LOSS"), 2);
    let trade = rig.trade();
    assert_eq!(trade.protected_qty, trade.legs[0].quantity);
    assert_eq!(rig.count("TAKE_PROFIT"), 2);

    // The stop is hit while the other limit still rests: that one goes too,
    // and nothing conditional is left for a later trade.
    let id = trade.position_id.unwrap();
    rig.fake().exit(id, d("49000"));
    let trade = rig.until_closed().await;
    assert!(trade.realized_pnl.unwrap() < Decimal::ZERO);
    assert_eq!(trade.issue, None);
    let fake = rig.fake();
    assert!(fake.algos.is_empty() && !fake.orders.iter().any(Fake::is_open));
}

#[tokio::test]
async fn an_unreadable_entry_order_does_not_stop_the_protection() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().bracket = false;
    rig.accepted(&range("1")).await;
    rig.fake().fail = vec!["order", "order/history"];
    rig.fake().fill_order(0, d("0.01"));
    assert!(!rig.trader().pass().await);
    assert_eq!(rig.trade().protected_qty, d("0.01"));
}

/// `protected` keeps what was seen last; the two times say how old that is.
#[tokio::test]
async fn a_status_says_when_the_stop_was_last_confirmed() {
    let mut rig = Rig::new(|_| {}).await;
    let opened = rig.accepted(&range("1")).await;
    assert!(opened.read_at_ms.is_some() && opened.stop_confirmed_at_ms.is_none());
    rig.fake().fill_order(0, d("0.01"));
    rig.passes(2).await;
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    let written = || fs::metadata(&path).unwrap().modified().unwrap();
    // Whether a pass moved the time of the read, and that of the stop.
    let moves = async |rig: &Rig| {
        let before = rig.trade().status();
        rig.passes(1).await;
        let after = rig.trade().status();
        assert!(after.protected && after.phase == TradePhase::Open);
        (
            after.read_at_ms > before.read_at_ms,
            after.stop_confirmed_at_ms > before.stop_confirmed_at_ms,
        )
    };
    let unchanged = written();
    assert_eq!(moves(&rig).await, (true, true));
    assert_eq!(written(), unchanged);

    for (unreadable, moved) in [
        (vec!["account/position/allPosition"], (false, false)),
        (vec!["openAlgoOrders"], (true, false)),
        (vec!["order", "openOrders", "order/history"], (false, true)),
    ] {
        rig.fake().fail = unreadable.clone();
        for _ in 0..2 {
            assert_eq!(moves(&rig).await, moved, "{unreadable:?}");
        }
        rig.fake().fail.clear();
        assert_eq!(moves(&rig).await, (true, true), "after {unreadable:?}");
    }

    // Nothing is known after a restart until WEEX was read.
    (rig.store, rig.desk) = load(rig.dir.path());
    let times = |trade: crate::TradeStatus| (trade.read_at_ms, trade.stop_confirmed_at_ms);
    assert_eq!(times(rig.trade().status()), (None, None));
    rig.fake().fail = vec!["account/position/allPosition"];
    rig.passes(1).await;
    assert_eq!(times(rig.trade().status()), (None, None));
    rig.fake().fail.clear();
    rig.passes(1).await;
    let (read, confirmed) = times(rig.trade().status());
    assert!(read.is_some() && confirmed.is_some());

    // Half covered, and WEEX takes no other stop.
    for stop in &mut rig.fake().algos {
        stop["quantity"] = json!("0.005");
    }
    rig.fake().reject_stops = true;
    rig.fake().ignore_close = true;
    rig.passes(2).await;
    let trade = rig.trade().status();
    assert!(!trade.protected && trade.read_at_ms > read);
    assert_eq!(trade.stop_confirmed_at_ms, confirmed);
}

#[tokio::test]
async fn the_stop_of_an_unfilled_entry_covers_nothing() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().bracket = false;
    rig.fake().early_stops = true;
    rig.accepted(&range("1")).await;
    // The filled entry's own stop is missing; the other entry's is listed.
    rig.fake().algos.remove(0);
    let filled = rig.trade().legs[0].quantity;
    rig.fake().fill_order(0, filled);
    rig.passes(3).await;
    let trade = rig.trade();
    let own = stop_id(&trade, 1).to_string();
    let placed = |fake: &Fake| {
        let stop = fake
            .algos
            .iter()
            .find(|o| o["clientAlgoId"] == own.as_str());
        stop.map(|o| d(o["quantity"].as_str().unwrap()))
    };
    assert_eq!(placed(&rig.fake()), Some(filled));
    assert_eq!(rig.count("STOP_LOSS"), 1);

    // Also when that entry was cancelled and its stop is still listed.
    let mut cancelled = trade.clone();
    cancelled.legs[1].state = LegState::Done;
    let listed = |trade: &CopiedTrade| {
        let mut order: AlgoOrder = serde_json::from_value(rig.fake().algos[0].clone()).unwrap();
        order.quantity = Some(trade.legs[1].quantity);
        covered(trade, &[order], trade.stop_loss)
    };
    assert_eq!(listed(&cancelled), Decimal::ZERO);
    cancelled.legs[1].state = LegState::NotPlaced;
    assert_eq!(listed(&cancelled), cancelled.legs[1].quantity);
}

#[tokio::test]
async fn an_owners_order_at_the_stop_price_is_not_our_stop() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let filled = rig.trade().filled();
    {
        let mut fake = rig.fake();
        fake.algos.retain(|o| o["triggerPrice"] != "49000");
        fake.algo("BTCUSDT", "LONG", "dip-buy", &json!("49000"), filled);
        fake.algos.last_mut().unwrap()["side"] = json!("BUY");
        fake.algo("BTCUSDT", "LONG", "target", &json!("49000"), filled);
        fake.algos.last_mut().unwrap()["orderType"] = json!("PROFIT_STOP");
    }
    rig.passes(2).await;
    assert_eq!(rig.count("STOP_LOSS"), 1);
    rig.assert_covered();
    rig.halt(true);
    rig.until_closed().await;
    let fake = rig.fake();
    let left: Vec<&Value> = fake.algos.iter().map(|o| &o["clientAlgoId"]).collect();
    assert_eq!(left, ["dip-buy", "target"]);
}

#[tokio::test]
async fn a_rate_limit_delays_the_stop_instead_of_closing() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().bracket = false;
    rig.fake().rate_limits = 1;
    rig.accepted(&market("1")).await;
    rig.assert_covered();
    assert!(rig.enabled());
    let secs = |retry_after_secs| rate_wait(&WeexError::RateLimited { retry_after_secs });
    assert_eq!(secs(Some(3)), Some(Duration::from_secs(3)));
    assert_eq!(secs(Some(3_600)), Some(MAX_RATE_WAIT));
}

#[tokio::test]
async fn without_a_stop_the_other_entry_goes_before_the_close() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().bracket = false;
    rig.fake().reject_stops = true;
    rig.accepted(&range("1")).await;
    rig.fake().fill_order(0, d("0.01"));
    rig.trader().pass().await;
    let log = rig.fake().log.clone();
    let at = |call: &str| log.iter().position(|entry| entry == call).unwrap();
    assert!(at("DELETE order") < at("POST closePositions"), "{log:?}");
    rig.until_closed().await;
}

#[tokio::test]
async fn a_take_profit_lost_in_a_crash_is_reported() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let mut trade = rig.trade();
    assert!(trade.take_profits.iter().all(|tp| tp.confirmed));
    // Written as sent, then the broker died; the first one did arrive.
    for tp in &mut trade.take_profits {
        tp.confirmed = false;
    }
    let lost = trade.take_profits[1].client_algo_id.clone();
    assert!(rig.trader().save(&trade));
    rig.fake()
        .algos
        .retain(|o| o["clientAlgoId"] != lost.as_str());
    rig.passes(1).await;
    let trade = rig.trade();
    assert_eq!(trade.issue, Some(TradeIssue::TakeProfitMissing));
    assert!(trade.take_profits[0].confirmed && !trade.take_profits[1].confirmed);
    assert_eq!(rig.count("TAKE_PROFIT"), 2);
}

// ---- an exchange that is behind or changes unseen ----

/// The second entry fills and its position closes at a profit, then the first
/// one fills into a new position, all between two passes.
async fn refilled() -> (Rig, Decimal) {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let (first, second) = (rig.trade().legs[0].quantity, rig.trade().legs[1].quantity);
    rig.fake().fill_order(1, second);
    rig.passes(2).await;
    let id = rig.trade().position_id.unwrap();
    rig.fake().exit(id, d("52000"));
    rig.fake().algos.clear();
    rig.fake().fill_order(0, first);
    (rig, first)
}

#[tokio::test]
async fn a_second_position_of_the_trade_is_adopted() {
    let (rig, size) = refilled().await;
    for _ in 0..40 {
        rig.passes(1).await;
        rig.assert_covered();
    }
    let trade = rig.trade();
    assert_eq!((trade.remaining, trade.issue), (size, None));
    // The first position's take-profits say nothing about this one.
    assert_eq!((trade.stop_loss, trade.tp1), (d("49000"), Tp1::Waiting));
    assert_eq!(trade.position_id, Some(rig.fake().positions[0].0));
    // Its take-profits are placed too, and both results are booked.
    assert_eq!(rig.count("TAKE_PROFIT"), 4);
    let id = trade.position_id.unwrap();
    rig.fake().exit(id, d("52000"));
    let trade = rig.until_closed().await;
    assert_eq!(trade.issue, None);
    let gain = trade.filled() * (d("52000") - trade.entry());
    assert!(trade.realized_pnl.unwrap() > gain * d("0.9"));
}

#[tokio::test]
async fn a_flatten_closes_the_second_position_too() {
    let (rig, _) = refilled().await;
    rig.halt(true);
    rig.until_closed().await;
    assert!(rig.fake().positions.is_empty());
    assert_eq!(rig.fake().stops_lost, 0);
    assert!(rig.resume().is_ok());
}

#[tokio::test]
async fn the_owners_next_position_is_not_adopted() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let (id, size) = (rig.trade().position_id.unwrap(), rig.trade().filled());
    rig.fake().exit(id, d("51000"));
    rig.fake().position("BTCUSDT", "LONG", size);
    rig.halt(true);
    rig.passes(40).await;
    assert_eq!(rig.count("POST closePositions"), 0);
    assert_eq!(rig.trade().issue, Some(TradeIssue::ForeignQuantity));
    // The trade ends when the owner's position does.
    rig.fake().positions.clear();
    assert!(rig.until_closed().await.realized_pnl.unwrap() > Decimal::ZERO);
}

#[tokio::test]
async fn a_new_position_is_ours_only_as_far_as_new_fills_explain_it() {
    // Without a readable history: what the old position held went with it.
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let (id, size) = (rig.trade().position_id.unwrap(), rig.trade().filled());
    rig.fake().exit(id, d("51000"));
    rig.fake().position("BTCUSDT", "LONG", size);
    rig.fake().fail = vec!["order/history"];
    rig.passes(1).await;
    assert!(rig.trade().is_mixed() && rig.trade().own_qty.is_zero());

    // The other entry filled into the old position unseen: the exits say so.
    let (rig, size) = refilled().await;
    let owners = rig.fake().positions[0].0;
    rig.fake().exit(owners, d("52000"));
    rig.fake().position("BTCUSDT", "LONG", size);
    rig.passes(1).await;
    assert!(rig.trade().is_mixed() && rig.trade().own_qty.is_zero());
}

#[tokio::test]
async fn a_fill_reported_after_the_position_closed_is_still_booked() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let size = rig.trade().legs[0].quantity;
    rig.fake().fill_order(0, size);
    let id = rig.fake().positions[0].0;
    rig.fake().exit(id, d("49000"));
    // The last report before the trade would end misses the fill.
    let mut trade = rig.trade();
    for leg in &mut trade.legs {
        leg.state = LegState::Done;
    }
    assert!(rig.trader().save(&trade));
    let trade = rig.until_closed().await;
    assert_eq!((trade.filled(), trade.issue), (size, None));
    assert!(trade.realized_pnl.unwrap() < Decimal::ZERO);
}

#[tokio::test]
async fn a_cancelled_report_that_misses_the_fill_keeps_the_stop() {
    for (reported, bracket) in [("0", true), ("0.01", false)] {
        let rig = Rig::new(|_| {}).await;
        rig.fake().bracket = bracket;
        rig.accepted(&range("1")).await;
        let size = rig.trade().legs[0].quantity;
        rig.fake().fill_order(0, size);
        for i in 0..2 {
            rig.fake().orders[i]["status"] = json!("CANCELED");
        }
        rig.fake().orders[0]["executedQty"] = json!(reported);
        rig.passes(1).await;
        assert_eq!(rig.trade().phase, TradePhase::Open);
        assert_eq!(rig.fake().stops_lost, 0);
        rig.fake().orders[0]["executedQty"] = json!(size.to_string());
        rig.passes(3).await;
        rig.assert_covered();
        assert!(!rig.trade().is_mixed() && rig.enabled());
        rig.halt(true);
        rig.until_closed().await;
        assert!(rig.fake().positions.is_empty() && rig.fake().algos.is_empty());
    }
}

#[tokio::test]
async fn a_late_report_and_a_late_position_list_do_not_end_the_trade() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let size = rig.trade().legs[0].quantity;
    let show = |late: bool| {
        let mut fake = rig.fake();
        fake.hide_positions = late;
        let executed = if late { Decimal::ZERO } else { size };
        fake.orders[0]["executedQty"] = json!(executed.to_string());
    };
    rig.fake().fill_order(0, size);
    for i in 0..2 {
        rig.fake().orders[i]["status"] = json!("CANCELED");
    }
    show(true);
    rig.passes(1).await;
    show(false);
    rig.passes(5).await;
    rig.assert_covered();
    assert!(rig.enabled() && rig.trade().issue.is_none());
}

#[tokio::test]
async fn a_final_order_that_cannot_be_read_again_keeps_the_trade() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    for i in 0..2 {
        rig.fake().orders[i]["status"] = json!("CANCELED");
    }
    rig.passes(1).await;
    assert!(rig
        .trade()
        .legs
        .iter()
        .all(|leg| leg.state == LegState::Done));
    rig.fake().fail = vec!["order", "order/history"];
    tokio::time::sleep(TIMING.confirm).await;
    rig.passes(1).await;
    assert!(rig.trade().is_open() && rig.trade().issue.is_none());
    // Not silently for ever.
    tokio::time::sleep(TIMING.unresolved).await;
    rig.passes(1).await;
    assert_eq!(rig.trade().issue, Some(TradeIssue::OrderUnresolved));
    rig.fake().fail.clear();
    assert_eq!(rig.until_closed().await.realized_pnl, Some(Decimal::ZERO));
}

#[tokio::test]
async fn an_adopted_position_starts_unprotected() {
    let (rig, size) = refilled().await;
    rig.fake().algos.clear();
    rig.fake().fail = vec!["openAlgoOrders"];
    rig.fake().ignore_close = true;
    rig.passes(3).await;
    let trade = rig.trade();
    assert_eq!(
        (trade.remaining, trade.protected_qty),
        (size, Decimal::ZERO)
    );
    assert!(!trade.status().protected);
}

#[tokio::test]
async fn a_flatten_after_downtime_leaves_what_the_owner_added() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let half = (rig.trade().filled() / Decimal::TWO).round_dp(4);
    // A take-profit and a buy of the same size between two passes.
    rig.fake().reduce(half, "");
    rig.fake().position("BTCUSDT", "LONG", half);
    rig.halt(true);
    rig.passes(20).await;
    assert_eq!(rig.count("POST closePositions"), 0);
    let trade = rig.trade();
    assert_eq!(trade.issue, Some(TradeIssue::ForeignQuantity));
    assert!(trade.status().protected);
}

#[tokio::test]
async fn an_exit_that_is_listed_twice_counts_once() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let half = (rig.trade().filled() / Decimal::TWO).round_dp(4);
    rig.fake().reduce(half, "");
    let copy = rig.fake().orders.last().unwrap().clone();
    // An older report of the same order, first in the list.
    let mut early = copy.clone();
    early["executedQty"] = json!("0.0001");
    rig.fake().orders.insert(0, early);
    rig.fake().orders.push(copy);
    rig.passes(2).await;
    let trade = rig.trade();
    let symbol = Symbol::new("BTCUSDT").unwrap();
    assert_eq!(rig.trader().exits(&trade, &symbol).await.unwrap().0, half);
    rig.halt(true);
    let trade = rig.until_closed().await;
    assert!(rig.fake().positions.is_empty() && trade.issue.is_none());
}

#[tokio::test]
async fn a_close_goes_on_when_the_exits_cannot_be_read() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().fail = vec!["order/history"];
    rig.halt(true);
    rig.passes(3).await;
    assert!(rig.fake().positions.is_empty());
    assert_eq!(rig.count("POST closePositions"), 1);
    // Its result is only booked once they can be.
    assert!(rig.trade().is_open());
    rig.fake().fail.clear();
    assert_eq!(rig.until_closed().await.issue, None);
}

#[tokio::test]
async fn a_missing_stop_does_not_close_what_the_owner_added() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let half = (rig.trade().filled() / Decimal::TWO).round_dp(4);
    rig.fake().reduce(half, "");
    rig.fake().position("BTCUSDT", "LONG", half);
    rig.fake().algos.clear();
    rig.fake().reject_stops = true;
    rig.passes(20).await;
    assert_eq!(rig.count("POST closePositions"), 0);
    assert_eq!(rig.fake().positions.len(), 1);
    assert_eq!(rig.disabled_reason(), Some(AutoDisable::StopFailed));
    let trade = rig.trade();
    assert_eq!(trade.issue, Some(TradeIssue::StopMissing));
    assert!(trade.is_mixed() && !trade.status().protected);
}

#[tokio::test]
async fn a_close_counts_entries_that_may_have_filled_as_ours() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let size = rig.trade().legs[0].quantity;
    rig.fake().fill_order(0, size);
    // No report of the fill, but the exits are readable.
    rig.fake().fail = vec!["order", "openOrders"];
    rig.halt(true);
    rig.passes(3).await;
    assert!(rig.fake().positions.is_empty());
    assert_eq!(rig.count("POST closePositions"), 1);

    let mut trade = trade_of();
    assert_eq!((most(&trade, true), most(&trade, false)), (d("0"), d("1")));
    trade.legs[0].state = LegState::Sent;
    assert_eq!((most(&trade, true), most(&trade, false)), (d("1"), d("1")));
}

#[tokio::test]
async fn a_position_keeps_its_stop_past_the_deadline_for_reading_orders() {
    for hidden in [false, true] {
        let rig = Rig::new(|_| {}).await;
        rig.accepted(&range("1")).await;
        let size = rig.trade().legs[0].quantity;
        rig.fake().fill_order(0, size);
        for i in 0..2 {
            rig.fake().orders[i]["status"] = json!("CANCELED");
        }
        rig.fake().orders[0]["executedQty"] = json!("0");
        rig.fake().hide_positions = hidden;
        rig.passes(1).await;
        rig.fake().fail = vec!["order", "order/history", "openOrders"];
        for _ in 0..3 {
            tokio::time::sleep(TIMING.unresolved).await;
            rig.passes(2).await;
        }
        assert_eq!(rig.trade().issue, Some(TradeIssue::OrderUnresolved));
        assert_eq!(rig.disabled_reason(), Some(AutoDisable::OrderUnresolved));
        assert_eq!(rig.count("POST closePositions"), 0);
        assert!(rig.trade().is_open() && rig.fake().stops_lost == 0);

        rig.fake().fail.clear();
        rig.fake().hide_positions = false;
        rig.fake().orders[0]["executedQty"] = json!(size.to_string());
        rig.passes(5).await;
        rig.assert_covered();
        rig.halt(true);
        if hidden {
            rig.until_closed().await;
            assert!(rig.fake().positions.is_empty() && rig.fake().algos.is_empty());
        } else {
            // What nothing explained for that long stays the owner's.
            assert_eq!(rig.trade().issue, Some(TradeIssue::ForeignQuantity));
            rig.passes(5).await;
            assert_eq!(rig.count("POST closePositions"), 0);
            rig.assert_covered_while(TradePhase::Closing);
        }
    }
}

#[test]
fn a_final_order_that_reports_more_starts_its_wait_again() {
    let mut leg = trade_of().legs.remove(0);
    let mut report = |status: &str, executed: &str, now| {
        let order = serde_json::from_value(json!({
            "orderId": 1, "clientOrderId": "jc1", "symbol": "BTCUSDT", "side": "BUY",
            "positionSide": "LONG", "status": status, "executedQty": executed,
        }));
        assert!(leg.update(&order.unwrap(), false, now));
        leg.final_since_ms
    };
    assert_eq!(report("NEW", "0", 1), None);
    assert_eq!(report("CANCELED", "0", 2), Some(2));
    assert_eq!(report("CANCELED", "0", 3), Some(2));
    assert_eq!(report("CANCELED", "0.5", 4), Some(4));
    assert_eq!(report("CANCELED", "0.5", 5), Some(4));
}

/// Fills, exits, restarts and, with `owner`, one purchase by the owner in a
/// random order, then a flatten. Nothing of ours may be left and no stop lost;
/// a position with the owner's quantity is never closed.
async fn random_history(seed: u64, owner: bool) {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    let mut rig = Rig::new(|_| {}).await;
    rig.fake().bracket = next(2) == 0;
    rig.accepted(&range("1")).await;
    let (mut added, mut trace) = (false, Vec::new());
    for _ in 0..10 {
        let half = |q: Decimal| (q / Decimal::TWO).round_dp(4);
        match next(8) {
            0..=2 => {
                let (i, whole) = (next(2) as usize, next(2) == 0);
                let mut fake = rig.fake();
                let order = fake.orders[i].clone();
                let of = |name: &str| d(order[name].as_str().unwrap());
                let left = of("origQty") - of("executedQty");
                let quantity = if whole { left } else { half(left) };
                if Fake::is_open(&order) && quantity > Decimal::ZERO {
                    fake.fill_order(i, quantity);
                    trace.push(format!("fill {i} {quantity}"));
                }
            }
            3 | 4 if !added && !rig.fake().positions.is_empty() => {
                let (whole, stops_go) = (next(3) == 0, next(2) == 0);
                let mut fake = rig.fake();
                let size = fake.positions[0].2;
                let quantity = if whole { size } else { half(size) };
                fake.reduce(quantity, "");
                if fake.positions.is_empty() && stops_go {
                    fake.algos.clear();
                }
                trace.push(format!("exit {quantity}"));
            }
            5 if owner && !added => {
                rig.fake().position("BTCUSDT", "LONG", d("0.005"));
                added = true;
                trace.push("owner".into());
            }
            6 => {
                (rig.store, rig.desk) = load(rig.dir.path());
                trace.push("restart".into());
            }
            _ => {}
        }
        // The owner never acts in the same interval as something else.
        let passes = if owner { 9 } else { next(4) as usize };
        rig.passes(passes).await;
        trace.push(format!("{passes} passes"));
        if !rig.trade().is_open() {
            break;
        }
    }
    let closes = rig.count("POST closePositions");
    rig.halt(true);
    for _ in 0..80 {
        if !rig.trade().is_open() {
            break;
        }
        rig.passes(1).await;
    }
    let (trade, fake) = (rig.trade(), rig.fake());
    let story = format!("seed {seed}: {trace:?} {trade:?} {:?}", fake.positions);
    assert_eq!(fake.stops_lost, 0, "{story}");
    if added {
        let now = fake.log.iter().filter(|c| *c == "POST closePositions");
        assert_eq!(now.count(), closes, "{story}");
    } else {
        assert!(!trade.is_open() && trade.issue.is_none(), "{story}");
        assert!(
            fake.positions.is_empty() && fake.algos.is_empty(),
            "{story}"
        );
    }
}

/// More with `COPIER_SEEDS=150`.
fn seeds(default: u64) -> std::ops::Range<u64> {
    let set = std::env::var("COPIER_SEEDS").ok();
    1..set.and_then(|n| n.parse().ok()).unwrap_or(default)
}

#[tokio::test]
async fn random_histories_end_flat() {
    for seed in seeds(16) {
        random_history(seed, false).await;
    }
}

#[tokio::test]
async fn random_histories_spare_the_owner() {
    for seed in seeds(8) {
        random_history(seed, true).await;
    }
}

#[tokio::test]
async fn an_unexplained_position_keeps_its_stops_and_the_trade() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let size = rig.trade().legs[0].quantity;
    rig.fake().fill_order(0, size);
    // The report never gets better.
    for i in 0..2 {
        rig.fake().orders[i]["status"] = json!("CANCELED");
        rig.fake().orders[i]["executedQty"] = json!("0");
    }
    rig.passes(30).await;
    let trade = rig.trade();
    assert!(trade.is_open());
    assert_eq!(trade.issue, Some(TradeIssue::ForeignQuantity));
    assert_eq!(rig.disabled_reason(), Some(AutoDisable::OrderUnresolved));
    assert_eq!(rig.fake().stops_lost, 0);
    assert_eq!(rig.fake().algos.len(), 1);
}

#[tokio::test]
async fn an_unnamed_resting_order_is_not_written_off() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().place.push_back(Place::LoseReplyAndName);
    rig.accepted(&range("1")).await;
    tokio::time::sleep(TIMING.unresolved).await;
    rig.passes(20).await;
    let trade = rig.trade();
    assert!(trade.is_open() && trade.legs[0].state == LegState::Sent);
    assert_eq!(trade.issue, Some(TradeIssue::OrderUnresolved));
    assert!(!rig.enabled() && rig.count("DELETE order") > 0);
    // The owner cancels it.
    rig.fake().orders[0]["status"] = json!("CANCELED");
    assert_eq!(rig.until_closed().await.realized_pnl, Some(Decimal::ZERO));
}

#[tokio::test]
async fn a_failed_read_does_not_disable_an_old_trade() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    tokio::time::sleep(TIMING.unresolved).await;
    rig.fake().fail = vec!["order", "openOrders"];
    rig.passes(1).await;
    rig.fake().fail.clear();
    rig.passes(2).await;
    assert!(rig.enabled() && rig.trade().issue.is_none());
    assert!(rig
        .trade()
        .legs
        .iter()
        .all(|leg| leg.unread_since_ms.is_none()));
    // It does when they keep failing.
    rig.fake().fail = vec!["order", "openOrders"];
    rig.passes(1).await;
    tokio::time::sleep(TIMING.unresolved).await;
    rig.passes(1).await;
    assert_eq!(rig.disabled_reason(), Some(AutoDisable::OrderUnresolved));
}

#[tokio::test]
async fn an_unknown_final_status_does_not_block_a_flatten() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    for i in 0..2 {
        rig.fake().orders[i]["status"] = json!("EXPIRED");
    }
    rig.halt(true);
    let trade = rig.until_closed().await;
    assert_eq!(
        (trade.realized_pnl, trade.issue),
        (Some(Decimal::ZERO), None)
    );
    assert!(rig.resume().is_ok());
}

#[tokio::test]
async fn a_long_history_does_not_block_a_flatten() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let id = rig.trade().position_id.unwrap();
    rig.fake().exit(id, d("49000"));
    // The fake repeats these on every page.
    let other = json!({"orderId": 9999, "clientOrderId": "x", "symbol": "BTCUSDT",
        "positionSide": "SHORT", "side": "SELL", "status": "CANCELED",
        "origQty": "1", "executedQty": "0"});
    rig.fake().orders.extend(vec![other; 100]);
    rig.halt(true);
    let trade = rig.until_closed().await;
    assert_eq!(trade.issue, Some(TradeIssue::PnlEstimated));
    assert_eq!(trade.realized_pnl, Some(-trade.risk));
    assert!(rig.resume().is_ok());
}

#[tokio::test]
async fn quantity_the_owner_adds_after_a_take_profit_is_not_closed() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let half = (rig.trade().filled() / Decimal::TWO).round_dp(4);
    rig.fake().positions[0].2 -= half;
    rig.passes(2).await;
    assert_eq!(rig.trade().own_qty, rig.fake().positions[0].2);
    rig.fake().positions[0].2 += half;
    rig.passes(20).await;
    assert_eq!(rig.trade().issue, Some(TradeIssue::ForeignQuantity));
    rig.halt(true);
    rig.passes(20).await;
    assert_eq!(rig.count("POST closePositions"), 0);
    assert!(rig.trade().protected_qty >= half);
}

#[test]
fn a_position_that_lags_behind_a_fill_stays_ours() {
    let mut trade = trade_of();
    trade.legs[0].filled = d("0.2");
    trade.add_fills(Decimal::ZERO, 1_000);
    let mut see = |size: &str, now| {
        let position = OnSymbol {
            count: 1,
            id: 7,
            size: d(size),
        };
        let most = most(&trade, true);
        observe_position(&mut trade, &position, most, now, 5_000);
        (trade.own_qty, trade.remaining, trade.is_mixed())
    };
    assert_eq!(see("0.1", 2_000), (d("0.2"), d("0.1"), false));
    assert_eq!(see("0.2", 3_000), (d("0.2"), d("0.2"), false));
    assert_eq!(see("0.1", 3_001), (d("0.1"), d("0.1"), false));
    assert_eq!(see("0.2", 4_000), (d("0.1"), d("0.1"), true));
}

#[test]
fn only_this_trades_exits_are_booked_and_nothing_overflows() {
    let mut trade = trade_of();
    trade.legs[0].filled = d("1");
    trade.legs[0].avg_price = Some(d("50000"));
    trade.legs[0].created_ms = 1_000;
    let exit = |time: u64, price: &str| -> Order {
        serde_json::from_value(json!({
            "orderId": time, "symbol": "BTCUSDT", "side": "SELL", "positionSide": "LONG",
            "status": "FILLED", "executedQty": "1", "avgPrice": price, "time": time,
        }))
        .unwrap()
    };
    trade.taker_fee = Decimal::ZERO;
    let orders = [exit(999, "40000"), exit(1_500, "51000")];
    assert_eq!(trade.realized(&orders), (d("1"), d("1000")));
    let huge = Decimal::MAX.to_string();
    trade.taker_fee = d("2");
    assert_eq!(trade.realized(&[exit(1_500, &huge)]), Default::default());
    let mut order = exit(1_500, &huge);
    order.executed_qty = Some(Decimal::MAX);
    let mut leg = trade.legs[0].clone();
    leg.quantity = d("2");
    assert!(leg.update(&order, false, 1));
    assert_eq!((leg.filled, leg.avg_price), (d("2"), Some(d("50000"))));
}

#[test]
fn a_partial_close_is_counted_once_and_is_no_take_profit() {
    // `trade_of` is a trade as part 1 wrote it, without the newer fields.
    let mut trade = trade_of();
    trade.legs[0].filled = d("1");
    trade.add_fills(Decimal::ZERO, 1);
    trade.remaining = d("0.5");
    let mut exit = trade.legs[0].clone();
    (exit.quantity, exit.filled) = (d("0.5"), d("0.5"));
    trade.exits.push(exit);
    // The position still shows the whole quantity: half is not ours.
    for _ in 0..2 {
        trade.take_off_exits();
        assert_eq!(trade.own_qty, d("0.5"));
    }
    trade.take_profits.push(TakeProfit {
        client_algo_id: "jc2".into(),
        trigger_price: d("51000"),
        quantity: d("0.5"),
        sent: true,
        confirmed: true,
    });
    assert!(!trade.take_profit_hit(&[]));
    trade.remaining = d("0.4");
    assert!(trade.take_profit_hit(&[]));
}

// ---- unknown outcomes ----

#[tokio::test]
async fn a_lost_reply_is_reconciled_by_client_order_id() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().place.push_back(Place::LoseReply);
    let trade = rig.accepted(&market("1")).await;
    assert!(trade.protected && !trade.reconciling && trade.issue.is_none());
    assert_eq!(rig.count("POST order"), 1);
    assert!(rig.enabled());
}

#[tokio::test]
async fn a_lost_order_blocks_the_symbol_then_stops_the_strategy() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().place.push_back(Place::LoseOrder);
    let trade = rig.accepted(&range("1")).await;
    assert!(trade.reconciling);
    // The second leg was not sent while the first is unknown.
    assert_eq!(rig.count("POST order"), 1);
    assert_eq!(
        rig.rejected(&market("2")).await,
        Reject::InstrumentAlreadyOpen
    );
    let trade = rig.until_closed().await;
    assert_eq!(trade.issue, Some(TradeIssue::OrderUnresolved));
    assert_eq!(trade.realized_pnl, Some(Decimal::ZERO));
    assert_eq!(rig.count("POST order"), 1);
    assert_eq!(rig.disabled_reason(), Some(AutoDisable::OrderUnresolved));
    assert!(!rig.enabled());
}

#[tokio::test]
async fn a_position_without_a_findable_order_is_protected_and_reported() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().bracket = false;
    rig.fake().place.push_back(Place::LoseReplyAndName);
    assert!(rig.accepted(&market("1")).await.reconciling);
    tokio::time::sleep(TIMING.unresolved).await;
    for _ in 0..3 {
        rig.trader().pass().await;
    }
    let trade = rig.trade();
    assert_eq!(trade.legs[0].state, LegState::Sent);
    assert!(trade.remaining > Decimal::ZERO && trade.protected_qty == trade.remaining);
    assert_eq!(trade.issue, Some(TradeIssue::OrderUnresolved));
    assert!(!rig.enabled());
    rig.halt(true);
    let trade = rig.until_closed().await;
    assert!(rig.fake().positions.is_empty() && rig.fake().algos.is_empty());
    assert_eq!(trade.realized_pnl, Some(-trade.risk));
    // The estimated result does not hide the order that was written off.
    assert_eq!(trade.issue, Some(TradeIssue::OrderUnresolved));
}

#[tokio::test]
async fn a_working_order_missing_from_the_open_orders_is_not_final() {
    for status in [
        "NEW",
        "PENDING",
        "UNTRIGGERED",
        "UNACTIVATED",
        "PARTIALLY_FILLED",
        "CANCELING",
    ] {
        for by_id in [None, Some("CANCELING"), Some("SOMETHING_NEW")] {
            let case = format!("{status}, by id {by_id:?}");
            let rig = Rig::new(|_| {}).await;
            rig.accepted(&range("1")).await;
            let first = rig.trade().legs[0].quantity;
            rig.fake().fill_order(0, first);
            rig.passes(2).await;
            rig.fake().open_in_history = Some(status);
            rig.fake().status_by_id = by_id;
            if by_id.is_none() {
                rig.fake().fail = vec!["order"];
            }
            rig.passes(1).await;
            let trade = rig.trade();
            assert_eq!(trade.legs[1].state, LegState::Live, "{case}");
            assert!(trade.status().entries_resting, "{case}");
            assert_eq!(trade.filled(), first, "{case}");
            // It is still cancelled, and the flatten ends after that.
            rig.halt(true);
            rig.passes(1).await;
            assert!(!rig.fake().orders.iter().any(Fake::is_open), "{case}");
            let trade = rig.until_closed().await;
            assert_eq!(trade.filled(), first, "{case}");
            assert!(!trade.status().entries_resting, "{case}");
            assert!(rig.resume().is_ok(), "{case}");
        }
    }
}

#[tokio::test]
async fn an_entry_that_keeps_working_after_its_cancel_is_reported() {
    for status in ["CANCELING", "PARTIALLY_FILLED"] {
        for stopped_by in ["cancel", "flatten", "disable", "exit"] {
            let case = format!("{status}, {stopped_by}");
            let mut rig = Rig::new(|_| {}).await;
            rig.accepted(&range("1")).await;
            let first = rig.trade().legs[0].quantity;
            rig.fake().fill_order(0, first);
            // Resting this long is no problem by itself.
            tokio::time::sleep(TIMING.unresolved).await;
            rig.passes(2).await;
            assert_eq!(rig.trade().issue, None, "{case}");
            // WEEX keeps listing it like this, whatever we send.
            rig.fake().orders[1]["status"] = json!(status);
            let id = rig.fake().positions[0].0;
            match stopped_by {
                "cancel" => drop(rig.applied(&reply("2", Action::Cancel)).await),
                "flatten" => rig.halt(true),
                "disable" => {
                    let mut store = lock(&rig.store);
                    let disabled = store.simulation.disable(&strategy(), whole_now());
                    disabled.unwrap();
                }
                _ => rig.fake().exit(id, d("49000")),
            }
            rig.passes(2).await;
            assert_eq!(rig.trade().issue, None, "{case}");
            // Neither more tries nor a restart start the clock again.
            tokio::time::sleep(TIMING.unresolved / 2).await;
            rig.passes(2).await;
            (rig.store, rig.desk) = load(rig.dir.path());
            tokio::time::sleep(TIMING.unresolved / 2).await;
            rig.passes(1).await;
            let trade = rig.trade();
            assert_eq!(trade.issue, Some(TradeIssue::OrderUnresolved), "{case}");
            assert!(!rig.enabled(), "{case}");
            // Nothing is given up: the order may still fill.
            assert!(trade.is_open(), "{case}");
            assert!(trade.status().entries_resting, "{case}");
            if stopped_by == "flatten" {
                assert!(rig.fake().positions.is_empty(), "{case}");
                assert_eq!(rig.resume(), Err(BrokerError::FlattenPending), "{case}");
            }
            let covered = rig.fake().positions.is_empty() || trade.status().protected;
            assert!(covered, "{case}");

            // It goes on by itself once WEEX gives a final status.
            rig.fake().orders[1]["status"] = json!("CANCELED");
            if ["cancel", "disable"].contains(&stopped_by) {
                rig.passes(2).await;
                assert!(!rig.trade().status().entries_resting, "{case}");
                rig.fake().exit(id, d("49000"));
            }
            rig.until_closed().await;
            assert!(rig.fake().algos.is_empty(), "{case}");
            if stopped_by == "flatten" {
                assert!(rig.resume().is_ok(), "{case}");
            }
        }
    }
}

#[tokio::test]
async fn an_outage_during_a_cancel_is_not_held_against_the_entry() {
    for outage in [
        "rate limit",
        "no answer to cancels",
        "WEEX unreachable",
        "broker off",
        "refused, then broker off",
    ] {
        for stopped_by in ["cancel", "halt"] {
            let case = format!("{outage}, {stopped_by}");
            let mut rig = Rig::new(|_| {}).await;
            rig.accepted(&range("1")).await;
            let first = rig.trade().legs[0].quantity;
            rig.fake().fill_order(0, first);
            rig.passes(2).await;
            let refused = outage.starts_with("refused");
            if refused {
                rig.fake().orders[1]["status"] = json!("CANCELING");
            } else if outage == "no answer to cancels" {
                rig.fake().broken_cancels = true;
            } else {
                rig.fake().cancel_limits = 100_000;
            }
            if stopped_by == "cancel" {
                rig.applied(&reply("2", Action::Cancel)).await;
            } else {
                rig.halt(false);
            }
            rig.passes(1).await;
            let answered = rig.trade().legs[1].cancel_answered_ms.is_some();
            assert_eq!(answered, refused, "{case}");
            if outage == "WEEX unreachable" {
                rig.fake().fail = vec![
                    "account/position/allPosition",
                    "order",
                    "openOrders",
                    "order/history",
                ];
            }
            if outage.ends_with("broker off") {
                tokio::time::sleep(TIMING.unresolved).await;
                (rig.store, rig.desk) = load(rig.dir.path());
            } else {
                for _ in 0..6 {
                    rig.passes(1).await;
                    tokio::time::sleep(TIMING.unresolved / 5).await;
                }
            }
            assert_eq!(rig.trade().issue, None, "{case}");
            if refused {
                rig.fake().orders[1]["status"] = json!("NEW");
            }
            rig.fake().fail.clear();
            rig.fake().cancel_limits = 0;
            rig.fake().broken_cancels = false;
            rig.passes(2).await;
            let trade = rig.trade();
            assert_eq!(trade.issue, None, "{case}");
            assert!(rig.enabled(), "{case}");
            assert!(!trade.status().entries_resting, "{case}");
            assert!(trade.status().protected, "{case}");
        }
    }
}

#[tokio::test]
async fn a_refused_entry_ends_the_trade() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().place.push_back(Place::Reject);
    let trade = rig.accepted(&market("1")).await;
    assert_eq!(trade.phase, TradePhase::Closed);
    assert_eq!(trade.issue, Some(TradeIssue::EntryRejected));
    let again = rig.open(&market("1")).await.unwrap();
    assert!(matches!(again, OpenReply::Duplicate { .. }));
    assert_eq!(rig.count("POST order"), 1);
}

// ---- halt and flatten ----

#[tokio::test]
async fn a_halt_stops_between_two_legs() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().halt_on_entry = Some(rig.desk.halted.clone());
    rig.accepted(&range("1")).await;
    assert_eq!(rig.count("POST order"), 1);
    // The leg that was already out does not rest through the halt.
    rig.until_closed().await;
    assert_eq!(rig.count("DELETE order"), 1);
    assert!(rig.fake().positions.is_empty());
}

#[tokio::test]
async fn a_halt_keeps_the_stop_but_not_the_take_profits() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().bracket = false;
    rig.fake().halt_on_entry = Some(rig.desk.halted.clone());
    let trade = rig.accepted(&market("1")).await;
    assert!(trade.protected);
    assert_eq!((rig.count("STOP_LOSS"), rig.count("TAKE_PROFIT")), (1, 0));
    assert!(rig.trader().pass().await);
    rig.resume().unwrap();
    assert!(rig.trader().pass().await);
    assert_eq!(rig.count("TAKE_PROFIT"), 2);
}

#[tokio::test]
async fn flatten_closes_copied_trades_only() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let own = rig.trade().position_id.unwrap();
    let other = rig.fake().position("ETHUSDT", "LONG", d("3"));
    let opposite = rig.fake().position("BTCUSDT", "SHORT", d("1"));
    rig.halt(true);
    assert_eq!(rig.resume(), Err(BrokerError::FlattenPending));
    let trade = rig.until_closed().await;
    assert_ne!(own, other);
    let left: Vec<u64> = rig.fake().positions.iter().map(|p| p.0).collect();
    assert_eq!(left, [other, opposite]);
    assert!(rig.fake().algos.is_empty());
    assert_eq!(trade.issue, None);
    // The stop was cancelled only after the close.
    let log = rig.fake().log.clone();
    let at = |call: &str| log.iter().position(|entry| entry == call).unwrap();
    assert!(
        at("POST closePositions") < at("DELETE algoOrder"),
        "{log:?}"
    );
    assert!(!rig.resume().unwrap().halted);
}

#[tokio::test]
async fn a_position_with_the_owners_quantity_is_never_closed() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let id = rig.trade().position_id.unwrap();
    rig.fake().position("BTCUSDT", "LONG", d("0.5"));
    rig.halt(true);
    for _ in 0..20 {
        rig.trader().pass().await;
        tokio::time::sleep(TIMING.tick).await;
    }
    assert_eq!(rig.count("POST closePositions"), 0);
    let trade = rig.trade();
    assert_eq!(trade.issue, Some(TradeIssue::ForeignQuantity));
    assert!(trade.protected_qty >= trade.filled());
    assert_eq!(rig.resume(), Err(BrokerError::FlattenPending));
    // The owner closes it; the flatten then completes.
    rig.fake().exit(id, d("50000"));
    rig.until_closed().await;
    assert!(rig.resume().is_ok());
}

#[tokio::test]
async fn a_close_that_keeps_failing_is_reported_and_keeps_the_stop() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().ignore_close = true;
    rig.halt(true);
    for _ in 0..MAX_CLOSE_ATTEMPTS {
        rig.trader().pass().await;
    }
    assert_eq!(rig.trade().issue, Some(TradeIssue::CloseFailed));
    assert_eq!(rig.disabled_reason(), Some(AutoDisable::CloseFailed));
    assert_eq!(rig.count("DELETE algoOrder"), 0);
    rig.fake().ignore_close = false;
    rig.until_closed().await;
}

#[tokio::test]
async fn a_halt_or_disable_cancels_entries_while_a_pass_is_blocked() {
    for halt in [true, false] {
        let rig = Rig::new(|_| {}).await;
        rig.accepted(&range("1")).await;
        rig.fake().fail = vec!["account/position/allPosition"];
        // Another sequence runs for as long as this test takes.
        let _busy = rig.desk.sequence.lock().await;
        let trader = rig.trader();
        let owner = async {
            tokio::time::sleep(TIMING.max_tick * 2).await;
            assert_eq!(rig.count("DELETE order"), 0);
            if halt {
                trader.halt();
            } else {
                trader.auto_disable(&strategy(), AutoDisable::StopFailed);
            }
            while rig.fake().orders.iter().any(Fake::is_open) {
                tokio::time::sleep(TIMING.poll).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = rig.desk.watch(|| trader.pass()) => {}
                () = rig.desk.watch_entries(|| trader.cancel_unwanted_entries()) => {}
                () = owner => {}
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn waking_cancels_entries_without_waiting_for_a_tick() {
    let mut rig = Rig::new(|_| {}).await;
    rig.desk.timing.tick = Duration::from_secs(60);
    let calls = std::cell::Cell::new(0);
    let count = || {
        calls.set(calls.get() + 1);
        std::future::ready(None)
    };
    let wake = async {
        tokio::task::yield_now().await;
        rig.desk.wake();
        while calls.get() < 2 {
            tokio::task::yield_now().await;
        }
        rig.desk.stop();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(rig.desk.watch_entries(count), wake)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_service_cancels_entries_at_once_while_a_pass_is_blocked() {
    for kind in ["halt", "disable", "tighten"] {
        let rig = Rig::new(|m| m.instruments.push("ETHUSDT".into())).await;
        rig.accepted(&range("1")).await;
        let Rig {
            dir,
            fake,
            store,
            mut desk,
            client,
        } = rig;
        desk.timing.tick = Duration::from_secs(60);
        let mut state = store.into_inner().unwrap();
        let uid = unsafe { libc::geteuid() };
        let now = whole_now();
        let production =
            Desk::open(dir.path(), uid, Environment::Production, &mut state, now).unwrap();
        let mut mandate = state.simulation.state().strategies[&strategy()]
            .mandate
            .clone();
        let broker = Arc::new(Broker {
            store: Mutex::new(state),
            keys: None,
            clients: Clients {
                simulation: Some(client),
                ..creds::build_clients(None, false)
            },
            live_enabled: false,
            core_uid: uid,
            simulation: desk,
            production,
            requests: Default::default(),
        });
        let busy = broker.simulation.sequence.lock().await;
        let listener = tokio::net::UnixListener::bind(dir.path().join("socket")).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let service = tokio::spawn(server::serve(listener, broker.clone(), async {
            let _ = stopped.await;
        }));
        // Past the round at the start; the next one is a minute away.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(fake.lock().unwrap().orders.iter().any(Fake::is_open));
        let request = match kind {
            "halt" => BrokerRequest::Halt {
                flatten: false,
                environment: None,
            },
            "disable" => BrokerRequest::Disable {
                strategy_id: strategy(),
                environment: Environment::Simulation,
            },
            // The instrument of the resting entries is no longer allowed.
            _ => {
                mandate.instruments.remove(0);
                BrokerRequest::Tighten {
                    strategy_id: strategy(),
                    mandate,
                }
            }
        };
        server::execute(&broker, request, now).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while fake.lock().unwrap().orders.iter().any(Fake::is_open) {
                tokio::time::sleep(TIMING.poll).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("entries still rest after {kind}"));
        drop(busy);
        stop.send(()).unwrap();
        service.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn cancelling_entries_stops_at_a_rate_limit_and_waits() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    rig.halt(false);
    rig.fake().cancel_limits = 1;
    let trader = rig.trader();
    let second = Some(Duration::from_secs(1));
    assert_eq!(trader.cancel_unwanted_entries().await, second);
    // The other entry was not tried.
    assert_eq!(rig.count("DELETE order"), 1);
    assert_eq!(trader.cancel_unwanted_entries().await, None);
    assert_eq!(rig.count("DELETE order"), 3);

    // Being woken does not shorten the wait; stopping does.
    let calls = std::cell::Cell::new(0);
    let limited = || {
        calls.set(calls.get() + 1);
        std::future::ready(Some(Duration::from_secs(60)))
    };
    let owner = async {
        for _ in 0..5 {
            rig.desk.wake();
            tokio::time::sleep(TIMING.poll).await;
        }
        assert_eq!(calls.get(), 1);
        rig.desk.stop();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(rig.desk.watch_entries(limited), owner)
    })
    .await
    .unwrap();
}

// ---- follow-ups ----

#[tokio::test]
async fn a_stop_moves_without_a_gap_and_only_once() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().price = d("50400");
    let calls = rig.fake().log.len();
    let move_sl = reply("2", Action::UpdateSl(d("49500")));
    assert_eq!(rig.applied(&move_sl).await, []);
    let trade = rig.trade();
    assert_eq!((trade.stop_loss, trade.new_stop), (d("49500"), None));
    assert_eq!(rig.fake().stops(), [(d("49500"), trade.remaining)]);
    // The new one is there before the old one goes.
    assert_eq!(
        rig.fake().log[calls..],
        ["STOP_LOSS", "DELETE algoOrder"],
        "{:?}",
        rig.fake().log
    );
    assert!(!rig.fake().unprotected && trade.status().protected);

    // Repeated, edited and repeated after a restart: nothing more happens.
    let mut edited = reply("2-e1700000000000", Action::CloseAll);
    for request in [&move_sl, &edited] {
        assert_eq!(rig.follow(request).await, Ok(FollowupReply::Duplicate));
    }
    // A looser stop is refused, and says so.
    edited = reply("3", Action::UpdateSl(d("49100")));
    assert_eq!(
        rig.applied(&edited).await,
        [(
            Action::UpdateSl(d("49100")),
            SkipReason::Risk(Reject::RiskIncreasing)
        )]
    );
    assert!(rig.trader().pass().await);
    assert_eq!(rig.fake().log.len(), calls + 2);
}

#[tokio::test]
async fn a_stop_that_cannot_move_stays() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().price = d("50400");
    rig.fake().reject_stops = true;
    assert_eq!(rig.applied(&reply("2", Action::MoveSlToEntry)).await, []);
    let trade = rig.trade();
    assert_eq!(trade.issue, Some(TradeIssue::StopMoveFailed));
    assert_eq!((trade.stop_loss, trade.new_stop), (d("49000"), None));
    assert_eq!(trade.phase, TradePhase::Open);
    assert_eq!(rig.fake().stops(), [(d("49000"), trade.remaining)]);
    assert!(rig.enabled() && rig.count("DELETE algoOrder") == 0);
}

#[tokio::test]
async fn a_stop_move_survives_a_restart_halfway() {
    let mut rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().price = d("50400");
    // The goal was written, then the broker stopped.
    let mut trade = rig.trade();
    trade.new_stop = Some(d("49500"));
    assert!(rig.trader().save(&trade));
    (rig.store, rig.desk) = load(rig.dir.path());
    rig.trader().pass().await;
    // And again after the switch, before the old stop was cancelled.
    assert_eq!(rig.fake().stops().len(), 2);
    (rig.store, rig.desk) = load(rig.dir.path());
    rig.trader().pass().await;
    assert_eq!(rig.fake().stops(), [(d("49500"), rig.trade().remaining)]);
    assert!(!rig.fake().unprotected && rig.count("STOP_LOSS") == 1);
}

#[tokio::test]
async fn a_partial_close_happens_once() {
    let mut rig = Rig::new(|_| {}).await;
    let opened = rig.accepted(&market("1")).await.remaining;
    let half = Action::ClosePartial(d("50"));
    // Executed, but the answer is lost: found again by its client order id.
    rig.fake().place.push_back(Place::LoseReply);
    assert_eq!(rig.applied(&reply("2", half)).await, []);
    let left = rig.fake().positions[0].2;
    assert!(left < opened && left >= opened / Decimal::TWO, "{left}");
    let trade = rig.trade();
    assert_eq!(trade.remaining, left);
    assert_eq!(trade.exits[0].state, LegState::Done);
    assert!(trade.status().protected && !trade.is_mixed() && trade.issue.is_none());
    // Our own close is not a take-profit that was hit.
    assert_eq!(trade.tp1, Tp1::Waiting);

    let edited = reply("2-e1700000000000", Action::ClosePartial(d("75")));
    for request in [&reply("2", half), &edited] {
        assert_eq!(rig.follow(request).await, Ok(FollowupReply::Duplicate));
    }
    (rig.store, rig.desk) = load(rig.dir.path());
    assert_eq!(
        rig.follow(&reply("2", half)).await,
        Err(BrokerError::NotReconciled)
    );
    assert!(rig.trader().pass().await);
    assert_eq!(
        rig.follow(&reply("2", half)).await,
        Ok(FollowupReply::Duplicate)
    );
    assert_eq!(
        (rig.count("POST order"), rig.fake().positions[0].2),
        (2, left)
    );

    // The whole result is booked, partial close included.
    let id = trade.position_id.unwrap();
    rig.fake().exit(id, d("51000"));
    let trade = rig.until_closed().await;
    assert!(trade.issue.is_none() && trade.realized_pnl.unwrap() > Decimal::ZERO);
}

#[tokio::test]
async fn a_partial_close_that_fails_is_not_sent_again() {
    for (place, issue) in [
        (Place::Reject, TradeIssue::PartialCloseFailed),
        (Place::LoseOrder, TradeIssue::OrderUnresolved),
    ] {
        let rig = Rig::new(|_| {}).await;
        let opened = rig.accepted(&market("1")).await.remaining;
        rig.fake().place.push_back(place);
        let half = Action::ClosePartial(d("50"));
        assert_eq!(rig.applied(&reply("2", half)).await, []);
        if place == Place::LoseOrder {
            // Its share is unknown until the first one is settled.
            assert_eq!(rig.follow(&reply("3", half)).await, Err(BrokerError::Busy));
        }
        tokio::time::sleep(TIMING.unresolved).await;
        rig.trader().pass().await;
        let trade = rig.trade();
        assert_eq!(trade.issue, Some(issue));
        assert_eq!(trade.exits[0].state, LegState::NotPlaced);
        assert_eq!((trade.remaining, rig.count("POST order")), (opened, 2));
        assert!(trade.status().protected && trade.phase == TradePhase::Open);
    }
}

/// Take-profits are not resized, so together they exceed what a partial close
/// leaves. What the broker can guarantee is that each one names the position
/// side it closes. That WEEX then closes at most the open quantity is an
/// assumption, which `Fake::reduce` models; the simulation has to confirm it.
#[tokio::test]
async fn take_profits_larger_than_the_rest_only_close() {
    let rig = Rig::new(|_| {}).await;
    let trade = rig.accepted(&market("1")).await;
    assert_eq!(trade.take_profits, [d("51000"), d("52000")]);
    assert_eq!(trade.leverage, Some(rig.fake().leverage));
    let most = Action::ClosePartial(d("80"));
    assert_eq!(rig.applied(&reply("2", most)).await, []);
    let left = rig.trade().remaining;
    let sent = rig.fake().conditionals.clone();
    let targets = sent.iter().filter(|o| o["planType"] == "TAKE_PROFIT");
    let first = targets.clone().next().unwrap();
    assert!(d(first["quantity"].as_str().unwrap()) > left);
    for order in targets {
        assert_eq!(order["positionSide"], "LONG");
        assert_eq!(order["symbol"], "BTCUSDT");
    }

    // The first one closes the rest; the broker then removes the other.
    rig.fake().hit_take_profit();
    assert!(rig.fake().positions.is_empty());
    let trade = rig.until_closed().await;
    assert_eq!(trade.issue, None);
    assert!(trade.realized_pnl.unwrap() > Decimal::ZERO);
    let fake = rig.fake();
    assert!(fake.positions.is_empty());
    // Nothing is left that could still trigger.
    assert!(fake.algos.is_empty());
}

#[tokio::test]
async fn tp1_moves_the_stop_to_the_entry_once() {
    // Seen on the exchange, announced in the channel, in either order.
    for announced_first in [false, true] {
        let rig = Rig::new(|_| {}).await;
        rig.accepted(&market("1")).await;
        rig.fake().price = d("50400");
        let announced = reply("2", Action::Tp1Hit);
        if announced_first {
            assert_eq!(rig.applied(&announced).await, []);
        }
        rig.fake().hit_take_profit();
        rig.trader().pass().await;
        rig.trader().pass().await;
        if !announced_first {
            assert_eq!(rig.applied(&announced).await, []);
        }
        let trade = rig.trade();
        assert_eq!((trade.stop_loss, trade.tp1), (d("50000"), Tp1::Handled));
        assert_eq!(rig.count("STOP_LOSS"), 1);
        assert_eq!(rig.fake().stops().len(), 1);
        assert!(!rig.fake().unprotected && trade.status().protected);
    }
}

#[tokio::test]
async fn tp1_waits_for_the_price_and_follows_the_setting() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().hit_take_profit();
    // Back below the entry before the broker looked.
    rig.fake().price = d("49900");
    rig.trader().pass().await;
    assert_eq!(rig.trade().tp1, Tp1::Hit);
    assert_eq!(rig.count("STOP_LOSS"), 0);
    rig.fake().price = d("50400");
    rig.trader().pass().await;
    assert_eq!(rig.trade().stop_loss, d("50000"));

    let rig = Rig::new(|m| m.strategy.tp1_moves_sl_to_entry = false).await;
    rig.accepted(&market("1")).await;
    rig.fake().hit_take_profit();
    rig.trader().pass().await;
    assert_eq!(rig.applied(&reply("2", Action::Tp1Hit)).await, []);
    assert_eq!(rig.trade().stop_loss, d("49000"));

    // A take-profit WEEX refused is missing, not reached.
    let mut trade = rig.trade();
    trade
        .take_profits
        .iter_mut()
        .for_each(|tp| tp.confirmed = false);
    assert!(!trade.take_profit_hit(&[]));
}

#[tokio::test]
async fn a_followup_reaches_only_the_trade_it_names() {
    let rig = Rig::new(|_| {}).await;
    let close = |link| followup("2", link, &[Action::CloseAll]);
    assert_eq!(
        rig.follow(&close(Link::Reply)).await,
        Ok(FollowupReply::NoOpenTrade)
    );
    rig.accepted(&market("1")).await;
    let mut other = close(Link::LastSignal);
    other.target_message_id = "9".to_string().try_into().unwrap();
    assert_eq!(rig.follow(&other).await, Ok(FollowupReply::NoOpenTrade));
    let mut unknown = close(Link::Reply);
    unknown.strategy_id = StrategyId::try_from("beta".to_string()).unwrap();
    assert_eq!(
        rig.follow(&unknown).await,
        Err(BrokerError::UnknownStrategy)
    );

    // A second open trade of the strategy: only a reply is clear enough.
    let mut second = rig.trade();
    second.message_id = "8".to_string().try_into().unwrap();
    rig.desk
        .ledger()
        .update(|ledger| ledger.trades.insert(0, second))
        .unwrap();
    assert_eq!(
        rig.follow(&close(Link::LastSignal)).await,
        Ok(FollowupReply::NotUnique)
    );
    assert!(!rig.fake().positions.is_empty());
    rig.desk
        .ledger()
        .update(|ledger| ledger.trades.remove(0))
        .unwrap();
    assert_eq!(rig.applied(&close(Link::LastSignal)).await, []);
    assert_eq!(rig.until_closed().await.issue, None);
    // Closed: a repeat is known, anything new finds no trade.
    assert_eq!(
        rig.follow(&close(Link::Reply)).await,
        Ok(FollowupReply::Duplicate)
    );
    assert_eq!(
        rig.follow(&reply("3", Action::CloseAll)).await,
        Ok(FollowupReply::NoOpenTrade)
    );
    assert_eq!(rig.count("POST closePositions"), 1);
}

#[tokio::test]
async fn malformed_followups_are_refused() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let half = Action::ClosePartial(d("50"));
    let twice = [half, Action::ClosePartial(d("40"))];
    let mut early = reply("2", half);
    early.posted_at_ms -= 60_000;
    let mut late = reply("2", half);
    late.posted_at_ms += 60_000;
    for bad in [
        followup("2", Link::Reply, &[]),
        followup("2", Link::Reply, &twice),
        early,
        late,
    ] {
        assert_eq!(rig.follow(&bad).await, Err(BrokerError::InvalidRequest));
    }
    assert_eq!(rig.count("POST order"), 1);
}

#[tokio::test]
async fn an_edited_or_deleted_signal_only_lowers_risk() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let filled = rig.trade().legs[0].quantity;
    rig.fake().fill_order(0, filled);
    rig.trader().pass().await;
    rig.fake().price = d("50400");
    let denied = |action| (action, SkipReason::NotAllowedForLink);
    // Deleted: the other limit goes, the position stays.
    let deleted = [Action::Cancel, Action::CloseAll, Action::MoveSlToEntry];
    assert_eq!(
        rig.applied(&followup("1-d", Link::Delete, &deleted)).await,
        [denied(Action::CloseAll), denied(Action::MoveSlToEntry)]
    );
    assert!(!rig.fake().orders.iter().any(Fake::is_open));
    assert_eq!(rig.fake().positions[0].2, filled);
    assert_eq!(rig.trade().phase, TradePhase::Open);

    let edit = |id, sl| {
        let actions = [Action::UpdateSl(d(sl)), Action::ClosePartial(d("50"))];
        followup(id, Link::Edit, &actions)
    };
    let half = denied(Action::ClosePartial(d("50")));
    let looser = (
        Action::UpdateSl(d("48000")),
        SkipReason::Risk(Reject::RiskIncreasing),
    );
    assert_eq!(rig.applied(&edit("1-e1", "48000")).await, [half, looser]);
    assert_eq!(rig.applied(&edit("1-e2", "49500")).await, [half]);
    assert_eq!(rig.fake().stops(), [(d("49500"), filled)]);
    assert!(rig.count("POST order") == 2 && !rig.fake().unprotected);
}

#[tokio::test]
async fn an_edit_of_the_signal_can_cancel_what_still_waits() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let filled = rig.trade().legs[0].quantity;
    rig.fake().fill_order(0, filled);
    rig.passes(2).await;
    rig.fake().price = d("50400");
    // An earlier edit was handled. This is another change of the message.
    let stop = [Action::UpdateSl(d("48000"))];
    let looser = SkipReason::Risk(Reject::RiskIncreasing);
    assert_eq!(
        rig.applied(&followup("1-e1", Link::Edit, &stop)).await,
        [(stop[0], looser)]
    );
    assert!(rig.fake().orders.iter().any(Fake::is_open));
    let stops = rig.fake().stops();

    let close = [Action::Cancel, Action::CloseAll];
    let cancelled = followup("1-e2", Link::Edit, &close);
    assert_eq!(
        rig.applied(&cancelled).await,
        [(Action::CloseAll, SkipReason::NotAllowedForLink)]
    );
    assert!(!rig.fake().orders.iter().any(Fake::is_open));
    assert_eq!(rig.fake().positions[0].2, filled);
    assert_eq!(rig.fake().stops(), stops);
    assert_eq!(rig.trade().phase, TradePhase::Open);
    assert_eq!(rig.follow(&cancelled).await, Ok(FollowupReply::Duplicate));
    rig.assert_covered();
}

#[tokio::test]
async fn an_edit_cancels_a_trade_that_has_nothing_yet() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let request = followup("1-e1", Link::Edit, &[Action::Cancel]);
    assert_eq!(rig.applied(&request).await, []);
    rig.until_closed().await;
    assert_eq!((rig.count("DELETE order"), rig.count("POST order")), (2, 2));
}

#[tokio::test]
async fn a_followup_before_the_fill_can_only_cancel() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let half = Action::ClosePartial(d("50"));
    let request = followup("2", Link::Reply, &[Action::MoveSlToEntry, half]);
    assert_eq!(
        rig.applied(&request).await,
        [
            (Action::MoveSlToEntry, SkipReason::NoPosition),
            (half, SkipReason::NoPosition)
        ]
    );
    assert_eq!(rig.count("DELETE order"), 0);
    assert_eq!(rig.applied(&reply("3", Action::Cancel)).await, []);
    let trade = rig.until_closed().await;
    assert_eq!((trade.realized_pnl, trade.issue), (Some(d("0")), None));
    assert_eq!(rig.count("DELETE order"), 2);
}

#[tokio::test]
async fn another_stop_before_the_fill_cancels_every_waiting_entry() {
    for link in [Link::Edit, Link::Reply] {
        for stop in ["49500", "48500"] {
            let rig = Rig::new(|_| {}).await;
            rig.accepted(&range("1")).await;
            // The stop it has, also as WEEX rounds it.
            for (id, same) in [("2", "49000"), ("3", "49000.00"), ("4", "48999.99999")] {
                let same = Action::UpdateSl(d(same));
                let skipped = rig.applied(&followup(id, link, &[same])).await;
                assert_eq!(skipped, [(same, SkipReason::NoPosition)]);
            }
            assert_eq!(rig.count("DELETE order"), 0);
            assert!(rig.trade().status().entries_resting);

            let other = Action::UpdateSl(d(stop));
            let skipped = rig.applied(&followup("5", link, &[other])).await;
            assert_eq!(skipped, [(other, SkipReason::EntryCancelled)]);
            assert!(!rig.fake().orders.iter().any(Fake::is_open));
            let trade = rig.until_closed().await;
            assert_eq!((trade.realized_pnl, trade.issue), (Some(d("0")), None));
            assert!(rig.enabled() && !trade.status().entries_resting);
            // Nothing opens it again.
            let again = rig.open(&range("1")).await.unwrap();
            assert!(matches!(again, OpenReply::Duplicate { .. }));
            let late = rig.follow(&followup("6", link, &[other])).await;
            assert_eq!(late, Ok(FollowupReply::NoOpenTrade));
            assert_eq!(rig.count("POST order"), 2);
        }
    }
}

/// A Core that missed the answer may keep asking.
#[tokio::test]
async fn an_entry_cancelled_by_another_stop_is_never_opened_again() {
    let mut rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let change = followup("1-e1", Link::Edit, &[Action::UpdateSl(d("49500"))]);
    let mut edited = range("1");
    edited.edited_at_ms = Some(edited.posted_at_ms + 1);
    edited.intent.sl = d("49500");
    rig.fake().broken_cancels = true;
    rig.applied(&change).await;
    // While the cancel is not confirmed, after it, and after a restart.
    for state in ["cancelling", "closed", "restarted"] {
        for open in [range("1"), edited.clone(), range("1")] {
            let again = rig.open(&open).await.unwrap();
            assert!(matches!(again, OpenReply::Duplicate { .. }), "{state}");
        }
        let again = rig.follow(&change).await.unwrap();
        assert_eq!(again, FollowupReply::Duplicate, "{state}");
        rig.fake().broken_cancels = false;
        rig.until_closed().await;
        if state == "closed" {
            (rig.store, rig.desk) = load(rig.dir.path());
            rig.passes(1).await;
        }
    }
    assert_eq!((rig.count("POST order"), rig.trade().filled()), (2, d("0")));
    assert!(!rig.fake().orders.iter().any(Fake::is_open));
}

#[tokio::test]
async fn what_fills_before_that_cancel_gets_the_tighter_stop() {
    // The last one is past the entries.
    for (stop, expected) in [("49500", "49500"), ("48500", "49000"), ("50500", "49000")] {
        let rig = Rig::new(|_| {}).await;
        rig.accepted(&range("1")).await;
        // WEEX takes no cancel, and the first entry fills meanwhile.
        rig.fake().broken_cancels = true;
        let other = Action::UpdateSl(d(stop));
        rig.applied(&reply("2", other)).await;
        let first = rig.trade().legs[0].quantity;
        rig.fake().fill_order(0, first);
        rig.fake().broken_cancels = false;
        rig.passes(6).await;
        let trade = rig.trade();
        assert_eq!((trade.filled(), trade.issue), (first, None), "{stop}");
        assert_eq!(trade.stop_loss, d(expected), "{stop}");
        assert!(!trade.status().entries_resting, "{stop}");
        assert!(trade.status().protected, "{stop}");
        assert!(!rig.fake().unprotected, "{stop}");
    }
}

#[tokio::test]
async fn during_a_halt_a_followup_protects_and_closes_but_sends_no_order() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().price = d("50400");
    rig.halt(false);
    let half = Action::ClosePartial(d("50"));
    let request = followup("2", Link::Reply, &[half, Action::MoveSlToEntry]);
    assert_eq!(
        rig.applied(&request).await,
        [(half, SkipReason::Risk(Reject::Halted))]
    );
    assert_eq!(rig.trade().stop_loss, d("50000"));
    assert_eq!(rig.count("POST order"), 1);
    assert_eq!(rig.applied(&reply("3", Action::CloseAll)).await, []);
    rig.until_closed().await;
    assert!(rig.fake().positions.is_empty());
}

#[tokio::test]
async fn a_followup_never_sells_the_owners_quantity() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().position("BTCUSDT", "LONG", d("0.5"));
    let half = Action::ClosePartial(d("50"));
    assert_eq!(
        rig.applied(&reply("2", half)).await,
        [(half, SkipReason::ForeignQuantity)]
    );
    assert_eq!(rig.count("POST order"), 1);
}

#[tokio::test]
async fn too_many_followups_leave_out_only_partial_closes() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let size = rig.trade().legs[0].quantity;
    rig.fake().fill_order(0, size);
    rig.passes(2).await;
    rig.fake().price = d("50400");
    let half = Action::ClosePartial(d("50"));
    // An edit of the signal that asks for what no edit may do takes no place.
    for i in 0..MAX_FOLLOWUPS {
        let edit = followup(&format!("1-e{i}"), Link::Edit, &[half]);
        let skipped = [(half, SkipReason::NotAllowedForLink)];
        assert_eq!(rig.applied(&edit).await, skipped);
    }
    assert!(rig.trade().followups.is_empty());

    let mut trade = rig.trade();
    trade.followups = (0..MAX_FOLLOWUPS)
        .map(|i| format!("f{i}").try_into().unwrap())
        .collect();
    assert!(rig.trader().save(&trade));
    assert_eq!(
        rig.applied(&reply("2", half)).await,
        [(half, SkipReason::TooManyFollowups)]
    );
    assert_eq!(rig.applied(&reply("3", Action::Cancel)).await, []);
    assert!(!rig.fake().orders.iter().any(Fake::is_open));
    let stop = Action::UpdateSl(d("49500"));
    assert_eq!(rig.applied(&reply("4", stop)).await, []);
    assert_eq!(rig.trade().stop_loss, d("49500"));
    assert_eq!(rig.applied(&reply("5", Action::CloseAll)).await, []);
    rig.until_closed().await;
    assert_eq!(rig.count("POST order"), 2);
}

#[tokio::test]
async fn a_partial_close_leaves_what_the_owner_added() {
    // Also while another entry of the trade can still fill.
    for request in [market("1"), range("1")] {
        let rig = Rig::new(|_| {}).await;
        rig.accepted(&request).await;
        if rig.fake().positions.is_empty() {
            let size = rig.trade().legs[0].quantity;
            rig.fake().fill_order(0, size);
            rig.passes(2).await;
        }
        let orders = rig.count("POST order");
        let half = (rig.trade().remaining / Decimal::TWO).round_dp(4);
        rig.fake().reduce(half, "");
        rig.fake().position("BTCUSDT", "LONG", half);
        let most = Action::ClosePartial(d("80"));

        rig.fake().fail = vec!["order/history"];
        assert_eq!(
            rig.follow(&reply("2", most)).await,
            Err(BrokerError::ExchangeUnavailable)
        );
        rig.fake().fail.clear();
        // The refused one was not used up.
        assert_eq!(
            rig.applied(&reply("2", most)).await,
            [(most, SkipReason::ForeignQuantity)]
        );
        assert_eq!(rig.count("POST order"), orders);
        assert!(rig.trade().status().protected);
    }
}

#[tokio::test]
async fn a_refused_stop_move_after_tp1_is_tried_again() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().hit_take_profit();
    rig.fake().reject_stops = true;
    rig.passes(2).await;
    assert_eq!(rig.trade().tp1, Tp1::Hit);
    assert_eq!(rig.trade().issue, Some(TradeIssue::StopMoveFailed));
    rig.fake().reject_stops = false;
    rig.passes(3).await;
    let trade = rig.trade();
    assert_eq!((trade.stop_loss, trade.tp1), (d("50000"), Tp1::Handled));
    assert_eq!(trade.issue, None);
    assert_eq!(rig.fake().stops().len(), 1);
    assert!(!rig.fake().unprotected && rig.enabled());

    // Not for ever, and then it shows.
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().hit_take_profit();
    rig.fake().reject_stops = true;
    rig.passes(MAX_TP1_MOVES as usize + 5).await;
    let trade = rig.trade();
    assert_eq!((trade.stop_loss, trade.tp1), (d("49000"), Tp1::Handled));
    assert_eq!(trade.issue, Some(TradeIssue::StopMoveFailed));
    assert_eq!(rig.count("STOP_LOSS"), MAX_TP1_MOVES as usize);
    assert!(trade.status().protected && rig.enabled());
}

#[tokio::test]
async fn a_stop_that_appears_after_the_trade_closed_is_cancelled() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().price = d("50400");
    rig.fake().hide_moved_stops = true;
    let stop = Action::UpdateSl(d("49500"));
    assert_eq!(rig.applied(&reply("2", stop)).await, []);
    assert_eq!(rig.trade().issue, Some(TradeIssue::StopMoveFailed));
    rig.halt(true);
    rig.until_closed().await;
    assert_eq!(rig.fake().algos.len(), 1);

    rig.fake().hide_moved_stops = false;
    // Someone else's stop at the same price, by now.
    let trigger = json!("49500");
    rig.fake()
        .algo("BTCUSDT", "LONG", "owner", &trigger, d("0.01"));
    rig.passes(1).await;
    assert_eq!(rig.fake().algos.len(), 2, "too early to be the last look");
    tokio::time::sleep(TIMING.gone).await;
    rig.passes(2).await;
    assert_eq!(rig.fake().algos.len(), 1);
    assert_eq!(rig.fake().algos[0]["clientAlgoId"], "owner");
    assert!(!rig.trade().late_stop);
}

#[tokio::test]
async fn a_stop_that_triggers_between_two_reads_is_not_missing() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().stop_out = true;
    let trade = rig.until_closed().await;
    assert_eq!(trade.issue, None);
    assert!(trade.realized_pnl.unwrap() < Decimal::ZERO);
    assert!(rig.enabled() && rig.disabled_reason().is_none());
    assert_eq!(rig.count("POST closePositions"), 0);
}

#[tokio::test]
async fn what_a_stop_leaves_between_two_reads_gets_one_at_once() {
    let rig = Rig::new(|_| {}).await;
    let opened = rig.accepted(&market("1")).await.remaining;
    (rig.fake().stop_out, rig.fake().half_out) = (true, true);
    rig.passes(1).await;
    let trade = rig.trade();
    assert!(trade.remaining < opened && trade.issue.is_none());
    assert_eq!(rig.fake().stops(), [(d("49000"), trade.remaining)]);
    assert_eq!(rig.fake().positions[0].2, trade.remaining);
    assert!(trade.status().protected && rig.enabled());
    assert_eq!(rig.count("POST closePositions"), 0);
}

#[tokio::test]
async fn a_stop_that_was_sent_is_looked_for_until_it_is_seen() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().price = d("50400");
    let stop = |sl: &str| Action::UpdateSl(d(sl));
    assert_eq!(rig.applied(&reply("2", stop("49400"))).await, []);
    assert!(rig.trade().stop_loss == d("49400") && !rig.trade().late_stop);

    // Sent, and then the list cannot be read before the trade is closed.
    rig.fake().blind_after_stop = true;
    let _ = rig.follow(&reply("3", stop("49500"))).await;
    assert!(rig.trade().late_stop);
    rig.fake().hide_moved_stops = true;
    rig.fake().fail.clear();
    rig.halt(true);
    rig.until_closed().await;
    rig.fake().hide_moved_stops = false;
    assert!(!rig.fake().algos.is_empty());
    tokio::time::sleep(TIMING.gone).await;
    rig.passes(2).await;
    assert!(rig.fake().algos.is_empty() && !rig.trade().late_stop);
}

#[tokio::test]
async fn a_halted_partial_close_does_not_hold_up_a_stop_move() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().price = d("50400");
    rig.fake().fail = vec!["order/history"];
    rig.halt(false);
    let half = Action::ClosePartial(d("50"));
    let both = followup("2", Link::Reply, &[half, Action::MoveSlToEntry]);
    let halted = SkipReason::Risk(Reject::Halted);
    assert_eq!(rig.applied(&both).await, [(half, halted)]);
    assert!(rig.trade().stop_loss > d("49000"));
}

#[tokio::test]
async fn an_empty_ledger_does_not_claim_that_nothing_opened() {
    let mut rig = Rig::new(|_| {}).await;
    let since = |rig: &Rig| rig.desk.ledger().ledger().complete_since_ms();
    let first = since(&rig);
    let opened = rig.accepted(&market("1")).await.opened_at_ms;
    assert!(first <= opened);
    (rig.store, rig.desk) = load(rig.dir.path());
    assert_eq!(since(&rig), first);

    // From before the field: it may have been reset at any time.
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    let mut stored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    stored.as_object_mut().unwrap().remove("complete_since_ms");
    fs::write(&path, stored.to_string()).unwrap();
    let before = clock_ms();
    (rig.store, rig.desk) = load(rig.dir.path());
    assert!(since(&rig) >= before && !rig.desk.ledger().was_reset());
    assert_eq!(rig.trade().key(), "alpha:1");

    // Lost, with the position still there. A later restart knows nothing of
    // the reset, but the time stays.
    fs::write(&path, "{").unwrap();
    let before = clock_ms();
    (rig.store, rig.desk) = load(rig.dir.path());
    let reset = since(&rig);
    assert!(rig.desk.ledger().was_reset() && reset >= before && reset > opened);
    (rig.store, rig.desk) = load(rig.dir.path());
    assert!(!rig.desk.ledger().was_reset());
    assert_eq!(since(&rig), reset);
    assert!(rig.desk.ledger().ledger().trades.is_empty());
    assert_eq!(rig.fake().positions.len(), 1);
}

#[tokio::test]
async fn close_all_reports_what_it_makes_pointless() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let stop = Action::UpdateSl(d("49500"));
    let request = followup("2", Link::Reply, &[stop, Action::CloseAll]);
    assert_eq!(
        rig.applied(&request).await,
        [(stop, SkipReason::ClosingAll)]
    );
    rig.until_closed().await;
    assert!(rig.fake().positions.is_empty() && rig.count("STOP_LOSS") == 0);
}

#[tokio::test]
async fn followups_on_a_short_buy_back_and_lower_the_stop() {
    let rig = Rig::new(|_| {}).await;
    let mut request = market("1");
    request.intent.side = SignalSide::Sell;
    request.intent.sl = d("51000");
    request.intent.tps = vec![d("49000"), d("48000")];
    let opened = rig.accepted(&request).await.remaining;
    assert_eq!(rig.trade().side, PositionSide::Short);
    rig.fake().price = d("49600");
    // The fake checks that the order buys on the short side.
    let half = Action::ClosePartial(d("50"));
    assert_eq!(rig.applied(&reply("2", half)).await, []);
    let trade = rig.trade();
    assert_eq!(trade.remaining, rig.fake().positions[0].2);
    assert!(trade.remaining < opened && !trade.is_mixed());

    let looser = Action::UpdateSl(d("51500"));
    assert_eq!(
        rig.applied(&reply("3", looser)).await,
        [(looser, SkipReason::Risk(Reject::RiskIncreasing))]
    );
    assert_eq!(rig.applied(&reply("4", Action::MoveSlToEntry)).await, []);
    let trade = rig.trade();
    assert_eq!(trade.stop_loss, d("50000"));
    assert!(trade.status().protected && trade.issue.is_none());
    let fake = rig.fake();
    let stops = fake
        .algos
        .iter()
        .filter(|o| o["orderType"] == "STOP_MARKET");
    let stops: Vec<_> = stops
        .map(|o| (o["triggerPrice"].as_str().unwrap(), o["side"].clone()))
        .collect();
    assert_eq!(stops, [("50000", json!("BUY"))]);
}

#[tokio::test]
async fn a_halt_just_before_a_partial_close_stops_it() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let mut trade = rig.trade();
    let half = [Action::ClosePartial(d("50"))];
    let id = "2".to_string().try_into().unwrap();
    let trader = rig.trader();
    let mut skipped = Vec::new();
    let planned = trader.set_goals(&mut trade, &half, &id, &mut skipped);
    assert_eq!(planned.await, Ok(true));
    rig.halt(false);
    trader.send_partial_close(&mut trade).await;
    assert_eq!(rig.count("POST order"), 1);
    assert_eq!(rig.trade().exits[0].state, LegState::NotPlaced);
    assert_eq!(rig.trade().issue, Some(TradeIssue::PartialCloseFailed));
}

#[tokio::test]
async fn an_edited_followup_seen_first_counts_as_the_message() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let half = Action::ClosePartial(d("50"));
    assert_eq!(rig.applied(&reply("2-e1700000000000", half)).await, []);
    for id in ["2", "2-e1700000000001"] {
        assert_eq!(
            rig.follow(&reply(id, half)).await,
            Ok(FollowupReply::Duplicate)
        );
    }
    assert_eq!(rig.count("POST order"), 2);
}

/// Sends one request and returns the connection.
async fn send(socket: &std::path::Path, request: &BrokerRequest) -> tokio::net::UnixStream {
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let mut line = serde_json::to_vec(request).unwrap();
    line.push(b'\n');
    stream.write_all(&line).await.unwrap();
    stream
}

#[tokio::test]
async fn what_became_of_a_signal_can_be_asked() {
    let Rig {
        dir,
        fake: _fake,
        store,
        desk,
        client,
    } = Rig::new(|_| {}).await;
    let uid = unsafe { libc::geteuid() };
    let mut state = store.into_inner().unwrap();
    let env = Environment::Production;
    let production = Desk::open(dir.path(), uid, env, &mut state, whole_now()).unwrap();
    let broker = Arc::new(Broker {
        store: Mutex::new(state),
        keys: None,
        clients: Clients {
            simulation: Some(client),
            ..creds::build_clients(None, false)
        },
        live_enabled: false,
        core_uid: uid,
        simulation: desk,
        production,
        requests: Default::default(),
    });
    let socket = dir.path().join("socket");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let service = tokio::spawn(server::serve(
        listener,
        broker.clone(),
        std::future::pending(),
    ));
    let ask_in = |environment, id: &str, followup: Option<&str>| {
        let request = BrokerRequest::Trade {
            strategy_id: strategy(),
            environment,
            message_id: id.to_string().try_into().unwrap(),
            followup_id: followup.map(|id| id.to_string().try_into().unwrap()),
        };
        let socket = &socket;
        async move {
            let mut line = Vec::new();
            let mut stream = send(socket, &request).await;
            stream.read_to_end(&mut line).await.unwrap();
            let reply: Value = serde_json::from_slice(&line).unwrap();
            serde_json::from_value::<TradeReply>(reply["ok"].clone()).unwrap()
        }
    };
    let ask = |id, followup| ask_in(Environment::Simulation, id, followup);
    // The answer once nothing runs for the signal any more. Until then a
    // missing trade is never final.
    let settled = |id, followup| async move {
        let wait = async {
            loop {
                let reply = ask(id, followup).await;
                if !reply.running {
                    break reply;
                }
                tokio::time::sleep(TIMING.poll).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("still running")
    };
    let nothing = TradeReply {
        trade: None,
        running: false,
        ledger_since_ms: broker.simulation.ledger().ledger().complete_since_ms(),
        followup_handled: false,
    };
    assert_eq!(ask("1", None).await, nothing);

    // A connection that has not sent its request yet could be an Open.
    let silent = tokio::net::UnixStream::connect(&socket).await.unwrap();
    assert!(ask("1", None).await.running);
    drop(silent);
    assert_eq!(settled("1", None).await, nothing);

    // Two Opens whose callers are gone at once, while another sequence is
    // busy. No waiting: they count from the moment they were sent.
    let open = BrokerRequest::Open {
        request: Box::new(market("1")),
    };
    let busy = broker.simulation.sequence.lock().await;
    for _ in 0..2 {
        drop(send(&socket, &open).await);
        let reply = ask("1", None).await;
        assert!(reply.running && reply.trade.is_none());
    }
    // Only for that message, and only there.
    assert_eq!(settled("2", None).await, nothing);
    let live = ask_in(Environment::Production, "1", None).await;
    assert!(live.trade.is_none() && !live.running);
    assert!(ask("1", None).await.running);
    drop(busy);
    let opened = settled("1", None).await.trade.expect("it did open");
    assert_eq!(opened.phase, TradePhase::Open);

    // A follow-up is asked for by the message it is about.
    let mut request = reply("5-e7", Action::MoveSlToEntry);
    request.target_message_id = "1".to_string().try_into().unwrap();
    let followup = BrokerRequest::Followup {
        request: Box::new(request),
    };
    let busy = broker.simulation.sequence.lock().await;
    drop(send(&socket, &followup).await);
    let waiting = ask("1", Some("5-e7")).await;
    assert!(waiting.running && !waiting.followup_handled);
    assert!(waiting.trade.is_some());
    drop(busy);
    assert!(settled("1", Some("5-e7")).await.followup_handled);
    // Its own id only.
    assert!(!settled("1", Some("5")).await.followup_handled);
    assert!(!settled("1", None).await.followup_handled);

    // Refused: nothing was opened and nothing will be.
    let mut old = market("2");
    old.posted_at_ms = 1;
    let refused = BrokerRequest::Open {
        request: Box::new(old),
    };
    drop(send(&socket, &refused).await);
    assert_eq!(settled("2", None).await, nothing);

    // Closed before more trades than Status lists.
    let halt = BrokerRequest::Halt {
        flatten: true,
        environment: None,
    };
    server::execute(&broker, halt, whole_now()).unwrap();
    let ledger = || broker.simulation.ledger();
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let trade = ledger().ledger().trades[0].clone();
            if trade.phase == TradePhase::Closed {
                break trade;
            }
            tokio::time::sleep(TIMING.poll).await;
        }
    })
    .await
    .unwrap();
    let newer = (10..30).map(|i| {
        let mut trade = closed.clone();
        trade.message_id = format!("{i}").try_into().unwrap();
        trade
    });
    ledger().update(|l| l.trades.extend(newer)).unwrap();
    let listed = ledger().ledger().status();
    assert!(listed.iter().all(|t| t.message_id != closed.message_id));
    let kept = settled("1", Some("5-e7")).await;
    assert_eq!(kept.trade.unwrap().phase, TradePhase::Closed);
    assert!(kept.followup_handled);
    service.abort();
}

#[tokio::test]
async fn close_all_during_an_open_closes_what_it_opened() {
    let rig = Rig::new(|_| {}).await;
    let (trader, open, close) = (rig.trader(), market("1"), reply("2", Action::CloseAll));
    let (opened, closed) = tokio::join!(trader.open(&open), trader.followup(&close));
    assert!(matches!(opened, Ok(OpenReply::Accepted { .. })));
    assert!(matches!(closed, Ok(FollowupReply::Applied { .. })));
    rig.until_closed().await;
    assert!(rig.fake().positions.is_empty() && rig.fake().algos.is_empty());
}

#[tokio::test]
async fn an_unwritten_followup_sends_nothing() {
    if unsafe { libc::geteuid() } == 0 {
        return; // root ignores the directory mode
    }
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let mode = |mode| fs::set_permissions(rig.dir.path(), fs::Permissions::from_mode(mode));
    mode(0o500).unwrap();
    let half = reply("2", Action::ClosePartial(d("50")));
    let refused = rig.follow(&half).await;
    mode(0o700).unwrap();
    assert_eq!(refused, Err(BrokerError::StateUnavailable));
    assert!(rig.trade().exits.is_empty() && rig.trade().followups.is_empty());
    assert_eq!(rig.count("POST order"), 1);
}

// ---- ledger ----

#[tokio::test]
async fn a_ledger_is_only_reset_behind_a_written_halt() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    fs::write(&path, b"{").unwrap();
    let uid = unsafe { libc::geteuid() };
    let refuse = || Err(std::io::Error::other("no halt"));
    let opened = LedgerStore::open(rig.dir.path(), uid, Environment::Simulation, refuse);
    // No empty ledger that the next start would take for a good one.
    assert!(opened.is_err() && !path.exists());
    let (store, desk) = load(rig.dir.path());
    assert!(desk.halted.is_up() && desk.ledger().was_reset());
    assert!(lock(&store).simulation.halt_state().persisted);
}

#[tokio::test]
async fn the_account_counts_losses_and_open_risk() {
    let rig = Rig::new(|_| {}).await;
    let now = clock_ms();
    let hours = |n: u64| now - n * 3_600_000;
    let mut ledger = rig.desk.ledger().ledger().clone();
    let mut add = |id: &str, closed: Option<(u64, &str)>| {
        let mut trade = trade_of();
        trade.message_id = id.to_string().try_into().unwrap();
        trade.risk = d("7");
        if let Some((at, pnl)) = closed {
            trade.phase = TradePhase::Closed;
            trade.closed_at_ms = Some(at);
            trade.realized_pnl = Some(d(pnl));
        }
        ledger.trades.push(trade);
    };
    add("1", None);
    add("2", Some((hours(1), "5")));
    add("3", Some((hours(30), "-20")));
    add("4", Some((hours(24 * 7 + 1), "-100")));
    let account = ledger.account(None, now);
    assert_eq!((account.pnl_24h, account.pnl_7d), (d("5"), d("-15")));
    // A gain does not lower what is used.
    assert_eq!((account.daily_used, account.weekly_used), (d("7"), d("22")));
}

#[tokio::test]
async fn the_higher_maintenance_margin_picks_the_leverage() {
    // A stop 2 % away and 2.5 % from the mandate allow more than 5x.
    let of = |ratios: [&str; 2], cap: &str| {
        json!([{"symbol": "BTCUSDT", "brackets": [
            {"notionalFloor": "0", "notionalCap": cap, "maintMarginRatio": ratios[0]},
            {"notionalFloor": cap, "notionalCap": "9000000", "maintMarginRatio": ratios[1]},
        ]}])
    };
    for (limits, known, leverage) in [
        // Never lower than the mandate's.
        (of(["0.0015", "0.002"], "100"), Some("0.2"), 5),
        (of(["0.2", "0.3"], "2000000"), Some("20"), 4),
        // The largest position here is worth 50000, and a short of that 55000
        // at the widest stop.
        (of(["0.0015", "0.3"], "55001"), Some("0.15"), 5),
        (of(["0.0015", "0.3"], "55000"), Some("30"), 2),
        // Another contract comes first.
        (
            json!([{"symbol": "ETHUSDT", "brackets": []}, of(["0.2", "0.3"], "2000000")[0]]),
            Some("20"),
            4,
        ),
        // Not as documented: 10 % counts, and it shows.
        (of(["0.3", "1.5"], "100"), None, 5),
        (of(["0.3", "0"], "100"), None, 5),
        (of(["0.3", "x"], "100"), None, 5),
        (of(["0.3", "0.3"], "0"), None, 5),
        (json!([]), None, 5),
        (json!([{"symbol": "ETHUSDT", "brackets": []}]), None, 5),
        (json!([{"symbol": "BTCUSDT", "brackets": []}]), None, 5),
        (json!({"data": of(["0.3", "0.3"], "100")}), None, 5),
    ] {
        let rig = Rig::new(|_| {}).await;
        rig.fake().risk_limits = limits.clone();
        let trade = rig.accepted(&market("1")).await;
        assert_eq!(trade.weex_maintenance_margin_pct, known.map(d), "{limits}");
        assert_eq!(trade.leverage, Some(leverage), "{limits}");
    }
}

#[tokio::test]
async fn without_the_rate_of_weex_a_high_one_counts() {
    // With a stop this far away, 2.5 % from the mandate would allow 5x.
    let mut wide = market("1");
    wide.intent.sl = d("45200");
    for is_slow in [false, true] {
        let rig = Rig::new(|_| {}).await;
        if is_slow {
            rig.fake().slow = Some("market/riskLimits");
        } else {
            rig.fake().fail = vec!["market/riskLimits"];
        }
        let trade = rig.accepted(&wide).await;
        assert_eq!(trade.weex_maintenance_margin_pct, None);
        assert_eq!(trade.leverage, Some(4));
    }

    let rig = Rig::new(|_| {}).await;
    let trade = rig.accepted(&wide).await;
    assert_eq!(trade.leverage, Some(5));

    // Production opens nothing then.
    let (uid, env) = (unsafe { libc::geteuid() }, Environment::Production);
    let production = {
        let mut store = lock(&rig.store);
        Desk::open(rig.dir.path(), uid, env, &mut store, whole_now()).unwrap()
    };
    let trader = Trader {
        desk: &production,
        ..rig.trader()
    };
    let mandate = rig.trader().mandate(&strategy()).unwrap();
    let rules = trader.rules(&Symbol::new("BTCUSDT").unwrap()).await;
    let rules = rules.unwrap_or_else(|_| panic!("no rules"));
    let rate = async || trader.maintenance(&mandate, &rules, d("10000")).await;
    assert!(rate().await.is_ok_and(|rate| rate.is_some()));
    rig.fake().fail = vec!["market/riskLimits"];
    let refused = rate().await;
    let unavailable = BrokerError::ExchangeUnavailable;
    assert!(matches!(refused, Err(Refused::Broker(error)) if error == unavailable));
}

#[tokio::test]
async fn a_key_that_weex_refuses_opens_nothing() {
    let rig = Rig::new(|_| {}).await;
    for (read, status, expected) in [
        (
            "account/position/allPosition",
            401,
            BrokerError::CredentialsRefused,
        ),
        ("account/balance", 403, BrokerError::CredentialsRefused),
        ("account/balance", 503, BrokerError::ExchangeUnavailable),
        // Needs no key, so this says nothing about it.
        ("market/time", 403, BrokerError::ExchangeUnavailable),
    ] {
        rig.fake().fail = vec![read];
        rig.fake().fail_status = status;
        let reply = rig.open(&market("1")).await;
        assert_eq!(reply, Err(expected), "{read} {status}");
    }
    assert!(rig.fake().log.is_empty(), "nothing was sent");
    assert!(rig.desk.ledger().ledger().trades.is_empty());
}

const SIGNED_READS: [&str; 7] = [
    "account/balance",
    "account/position/allPosition",
    "account/symbolConfig",
    "openOrders",
    "openAlgoOrders",
    "order",
    "order/history",
];

#[tokio::test]
async fn a_refused_key_is_only_shown_and_ends_with_the_same_read() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().fail = SIGNED_READS.to_vec();
    rig.fake().fail_status = 401;
    rig.passes(1).await;
    assert!(rig.trader().equity().await.is_err());
    rig.fake().fail.clear();
    rig.passes(1).await;
    assert!(
        rig.client.is_key_refused(),
        "the balance was not read again"
    );
    // The trade is managed as ever.
    let stop = reply("2", Action::UpdateSl(d("49500")));
    assert_eq!(rig.applied(&stop).await, []);
    let trade = rig.trade();
    assert!(trade.status().protected && trade.stop_loss == d("49500"));
    assert!(rig.client.is_key_refused());
    rig.trader().equity().await.unwrap();
    assert!(!rig.client.is_key_refused());
}

#[tokio::test]
async fn a_refusal_halfway_through_a_pass_ends_with_the_read_by_id() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    rig.passes(1).await;
    assert!(!rig.client.is_key_refused());
    rig.fake().fail_status = 403;
    // The positions were read just before it. So the pass asks for the order,
    // and then for the lists.
    rig.fake().fail = vec!["order", "openOrders", "order/history"];
    rig.passes(1).await;
    assert!(rig.client.is_key_refused());
    // The order is readable again, so no pass needs a list.
    rig.fake().fail = vec!["openOrders", "order/history"];
    rig.passes(1).await;
    assert!(!rig.client.is_key_refused());

    // Only the history, which is read when the open orders lack one.
    let symbol = Symbol::new("BTCUSDT").unwrap();
    let history = rig.client.order_history(Some(&symbol), None, None, 0);
    assert!(history.await.is_err() && rig.client.is_key_refused());
    rig.passes(1).await;
    assert!(!rig.client.is_key_refused());
}

#[tokio::test]
async fn an_open_trade_that_a_refused_key_hides_needs_attention() {
    use crate::Issue::{CredentialsRefused, TradeNeedsAttention};
    let served = Served::new(TIMING.tick).await;
    for (fail, shown, unwatched) in [
        // The trade is still watched.
        (&["account/balance"][..], true, false),
        // The balance still works.
        (&SIGNED_READS[1..], true, true),
        (&[], false, false),
        (&SIGNED_READS[..], true, true),
    ] {
        {
            let mut fake = served.fake.lock().unwrap();
            (fake.fail, fake.fail_status) = (fail.to_vec(), 403);
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let status = served.broker.status();
                let has = |issue| status.issues.contains(&issue);
                if has(CredentialsRefused) == shown && has(TradeNeedsAttention) == unwatched {
                    break;
                }
                tokio::time::sleep(TIMING.poll).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{fail:?}: {:?}", served.broker.status().issues));
    }
    served.stop.send(()).unwrap();
}

#[tokio::test]
async fn a_refused_order_read_hides_no_trade_that_waits_for_none() {
    use crate::Issue::{CredentialsRefused, TradeNeedsAttention};
    let served = Served::new(TIMING.tick).await;
    let trade = || {
        let ledger = served.broker.simulation.ledger();
        let trade = ledger.ledger().trades[0].clone();
        trade
    };
    let client = served.broker.clients.simulation.as_ref().unwrap();
    let symbol = Symbol::new("BTCUSDT").unwrap();
    let second = trade().legs[1].quantity;
    assert!(trade().needs_orders());
    served.fake.lock().unwrap().fill_order(1, second);
    tokio::time::timeout(Duration::from_secs(5), async {
        while trade().needs_orders() {
            tokio::time::sleep(TIMING.poll).await;
        }
    })
    .await
    .unwrap();
    {
        let mut fake = served.fake.lock().unwrap();
        (fake.fail, fake.fail_status) = (vec!["openOrders"], 403);
    }
    // As the check before an entry on another symbol.
    assert!(client.open_orders(Some(&symbol), 0).await.is_err());
    let issues = served.broker.status().issues;
    assert!(issues.contains(&CredentialsRefused), "{issues:?}");
    assert!(!issues.contains(&TradeNeedsAttention), "{issues:?}");
    served.stop.send(()).unwrap();
}

#[tokio::test]
async fn a_failing_balance_read_is_not_repeated_at_once() {
    let mut rig = Rig::new(|_| {}).await;
    (rig.store, rig.desk) = load(rig.dir.path());
    rig.fake().fail = vec!["account/balance"];
    let trader = rig.trader();
    let before = rig.fake().balance_reads;
    // An order sequence is running, and the passes do not read it.
    let busy = rig.desk.sequence.lock().await;
    let watch = tokio::time::timeout(TIMING.balance * 5, trader.watch_balance());
    assert!(watch.await.is_err());
    drop(busy);
    let reads = rig.fake().balance_reads - before;
    assert!((2..=5).contains(&reads), "{reads}");
    assert_eq!(rig.desk.balance(), None);
    rig.passes(3).await;
    assert_eq!(rig.fake().balance_reads - before, reads);

    rig.fake().fail.clear();
    let _ = tokio::time::timeout(TIMING.balance, trader.watch_balance()).await;
    assert_eq!(rig.desk.balance().unwrap().equity, d("10000"));
}

#[tokio::test]
async fn an_old_signal_is_refused_for_good_without_weex() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().fail = vec!["market/time", "market/exchangeInfo", "openOrders"];
    let mut old = market("1");
    old.posted_at_ms -= 86_400_000;
    assert_eq!(rig.rejected(&old).await, Reject::SignalTooOld);
    assert!(rig.trader().open(&market("2")).await.is_err());
}

#[tokio::test]
async fn the_service_reads_the_balance_until_it_stops() {
    let mut rig = Rig::new(|_| {}).await;
    (rig.store, rig.desk) = load(rig.dir.path());
    let Rig {
        dir,
        fake,
        store,
        desk,
        client,
    } = rig;
    let uid = unsafe { libc::geteuid() };
    let mut state = store.into_inner().unwrap();
    let env = Environment::Production;
    let production = Desk::open(dir.path(), uid, env, &mut state, whole_now()).unwrap();
    let broker = Arc::new(Broker {
        store: Mutex::new(state),
        keys: None,
        clients: Clients {
            simulation: Some(client),
            ..creds::build_clients(None, false)
        },
        live_enabled: false,
        core_uid: uid,
        simulation: desk,
        production,
        requests: Default::default(),
    });
    let reads = || fake.lock().unwrap().balance_reads;
    let before = reads();
    let listener = tokio::net::UnixListener::bind(dir.path().join("socket")).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let service = tokio::spawn(server::serve(listener, broker.clone(), async {
        let _ = stopped.await;
    }));
    tokio::time::timeout(Duration::from_secs(5), async {
        while reads() < before + 3 {
            tokio::time::sleep(TIMING.poll).await;
        }
    })
    .await
    .expect("no balance task");
    assert_eq!(broker.simulation.balance().unwrap().equity, d("10000"));
    // No client, so nothing to read.
    assert_eq!(broker.production.balance(), None);

    // WEEX refuses the key, and takes it again.
    for (status, refused) in [
        (401, true),
        // These say nothing about the key.
        (503, true),
        (429, true),
        (200, false),
        (503, false),
        (403, true),
        (200, false),
    ] {
        {
            let mut fake = fake.lock().unwrap();
            fake.fail = vec!["account/balance"];
            fake.fail_status = status;
            if status == 200 {
                fake.fail.clear();
            }
        }
        // The second one is surely from after the change, and its end too.
        let before = reads();
        let read = async {
            while reads() < before + 3 {
                tokio::time::sleep(TIMING.poll).await;
            }
        };
        let read = tokio::time::timeout(Duration::from_secs(5), read).await;
        read.expect("no balance task");
        let issues = broker.status().issues;
        let shown = issues.contains(&crate::Issue::CredentialsRefused);
        assert_eq!(shown, refused, "{status}");
    }

    // A read in flight does not hold up the stop.
    fake.lock().unwrap().slow = Some("account/balance");
    tokio::time::sleep(TIMING.balance * 2).await;
    stop.send(()).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(1), service).await;
    ended.unwrap().unwrap().unwrap();
    // One that had reached WEEX may still count there; no new one follows.
    tokio::time::sleep(Duration::from_millis(1_600)).await;
    let last = reads();
    tokio::time::sleep(TIMING.balance * 4).await;
    assert_eq!(reads(), last);
}

#[tokio::test]
async fn a_reply_without_usdt_keeps_the_last_balance() {
    let rig = Rig::new(|_| {}).await;
    rig.trader().equity().await.unwrap();
    let known = rig.desk.balance();
    assert!(known.is_some());
    let max = Decimal::MIN.to_string();
    for rows in [
        json!([]),
        json!([{"asset": "BTC", "balance": "1", "availableBalance": "1"}]),
        json!([{"asset": "USDT", "balance": max, "availableBalance": "1", "unrealizePnl": "-5"}]),
    ] {
        rig.fake().balance = Some(rows);
        // Still zero for sizing, which refuses every signal.
        let sizing = rig.trader().equity().await.unwrap();
        assert_eq!(sizing, (Decimal::ZERO, Decimal::ZERO));
        assert_eq!(rig.desk.balance(), known);
    }
}

#[tokio::test]
async fn an_unreadable_contract_does_not_hide_the_others() {
    let rig = Rig::new(|_| {}).await;
    let contract = |symbol: &str| {
        json!({
            "symbol": symbol, "marginAsset": "USDT", "contractType": "PERPETUAL",
            "pricePrecision": 1, "quantityPrecision": 4, "maxLeverage": 100,
            "takerFeeRate": "0.0006", "minOrderSize": "0.0001", "maxOrderSize": "100",
        })
    };
    let mut odd = contract("BTCUSDT");
    odd.as_object_mut().unwrap().remove("takerFeeRate");
    rig.fake().contracts = Some(json!([odd, contract("ETHUSDT")]));
    let listed = rig.trader().symbols().await.unwrap().symbols;
    let names: Vec<_> = listed.iter().map(|s| s.symbol.as_str()).collect();
    assert_eq!(names, ["ETHUSDT"]);
    // WEEX may send the whole list for one symbol too.
    let refused = rig.trader().open(&market("1")).await;
    let reason = Reject::SymbolRulesMissing;
    assert_eq!(refused, Ok(OpenReply::Rejected { reason }));

    // Also when it is the only one: asking again would not help.
    rig.fake().contracts = Some(json!([odd]));
    let refused = rig.trader().open(&market("2")).await;
    assert_eq!(refused, Ok(OpenReply::Rejected { reason }));
    assert_eq!(
        rig.trader().symbols().await,
        Err(BrokerError::ExchangeUnavailable)
    );
}

#[test]
fn only_final_entries_are_not_resting() {
    let mut trade = trade_of();
    trade.read_since_start = true;
    trade.legs.push(trade.legs[0].clone());
    trade.legs[0].state = LegState::Done;
    for (state, resting) in [
        (LegState::Planned, true),
        (LegState::Sent, true),
        (LegState::Live, true),
        (LegState::Done, false),
        (LegState::NotPlaced, false),
    ] {
        trade.legs[1].state = state;
        assert_eq!(trade.status().entries_resting, resting, "{state:?}");
    }
    // After a restart an open trade must be read first, a closed one not.
    trade.read_since_start = false;
    assert!(trade.status().entries_resting);
    trade.phase = TradePhase::Closed;
    assert!(!trade.status().entries_resting);
}

#[tokio::test]
async fn a_cancel_removes_the_resting_entry_and_keeps_the_position() {
    let rig = Rig::new(|_| {}).await;
    let resting = || rig.trade().status().entries_resting;
    assert!(rig.accepted(&range("1")).await.entries_resting);
    let first = d(rig.fake().orders[0]["origQty"].as_str().unwrap());
    rig.fake().fill_order(0, first);
    rig.passes(2).await;
    let before = rig.trade();
    assert!(before.status().protected && resting());
    let stops = rig.fake().stops();
    let log = rig.fake().log.len();

    // WEEX refuses the cancel at first.
    rig.fake().cancel_limits = 1_000;
    let _ = rig.follow(&reply("2", Action::Cancel)).await;
    assert!(rig.trade().cancel_entries && resting());
    assert!(Fake::is_open(&rig.fake().orders[1]));
    // Then it takes one, but the order cannot be read after it.
    rig.fake().cancel_limits = 0;
    rig.fake().fail = vec!["order", "openOrders"];
    rig.passes(2).await;
    assert!(!Fake::is_open(&rig.fake().orders[1]));
    assert!(resting());
    rig.fake().fail.clear();
    rig.passes(2).await;
    assert!(!resting());

    // Nothing else changed, now and later.
    rig.passes(3).await;
    let after = rig.trade();
    assert_eq!((after.phase, after.issue), (TradePhase::Open, None));
    assert_eq!(after.remaining, first);
    assert_eq!(after.stop_loss, before.stop_loss);
    assert!(after.status().protected && rig.enabled());
    assert_eq!(rig.fake().stops(), stops);
    assert_eq!(rig.fake().positions[0].2, first);
    assert!(rig.fake().log[log..]
        .iter()
        .all(|call| call == "DELETE order"));
}

#[tokio::test]
async fn entries_count_as_resting_until_they_are_read_after_a_restart() {
    let mut rig = Rig::new(|_| {}).await;
    assert!(!rig.accepted(&market("1")).await.entries_resting);
    (rig.store, rig.desk) = load(rig.dir.path());
    let resting = |rig: &Rig| rig.trade().status().entries_resting;
    assert!(resting(&rig));
    rig.fake().fail = vec!["account/position/allPosition"];
    rig.passes(2).await;
    assert!(resting(&rig));
    rig.fake().fail.clear();
    rig.passes(1).await;
    assert!(!resting(&rig));
}

#[tokio::test]
async fn a_lost_entry_counts_as_resting_until_it_is_written_off() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().place.push_back(Place::LoseOrder);
    assert!(rig.accepted(&market("1")).await.entries_resting);
    let closed = rig.until_closed().await;
    assert_eq!(closed.legs[0].state, LegState::NotPlaced);
    assert!(!closed.status().entries_resting);

    // A refused one never rests.
    let rig = Rig::new(|_| {}).await;
    rig.fake().place.push_back(Place::Reject);
    assert!(!rig.accepted(&market("1")).await.entries_resting);
}

#[test]
fn a_status_with_full_ledgers_fits_in_a_reply() {
    let mut trade = trade_of();
    trade.strategy_id = "s".repeat(64).try_into().unwrap();
    trade.message_id = "m".repeat(64).try_into().unwrap();
    trade.symbol = "S".repeat(32);
    trade.tps = vec![Decimal::MIN; jarvis_copier_risk::MAX_TP_LEVELS];
    trade.issue = Some(TradeIssue::AppearedAfterRelease);
    trade.ended_by_owner = Some(ReleaseProof::OwnerStated);
    let mut status = trade.status();
    let number = d("-0.1234567890123456789012345678");
    status.moving_stop_to = Some(number);
    status.realized_pnl = Some(number);
    (status.filled, status.remaining) = (number, number);
    (status.entry, status.stop_loss) = (number, number);
    (status.closed_at_ms, status.leverage) = (Some(u64::MAX), Some(u32::MAX));
    status.weex_maintenance_margin_pct = Some(number);
    (status.stop_confirmed_at_ms, status.read_at_ms) = (Some(u64::MAX), Some(u64::MAX));
    let size = serde_json::to_vec(&status).unwrap().len() + 1;
    assert!(2 * crate::ledger::MAX_TRADES * size < crate::MAX_REPLY_BYTES * 9 / 10);
}

/// The first version had no follow-ups. An upgrade must not set its ledger
/// aside while it names open trades.
#[tokio::test]
async fn a_ledger_of_the_first_version_keeps_its_open_trade() {
    let first = [
        "strategy_id message_id posted_at_ms edited_at_ms opened_at_ms symbol side strategy",
        "stop_loss tps risk taker_fee phase legs position_id remaining own_qty fill_since_ms",
        "held_qty absent_since_ms excess_since_ms foreign protected_qty stop_attempts",
        "close_attempts tp_planned_qty take_profits closed_at_ms realized_pnl issue",
    ]
    .join(" ");
    let first: Vec<_> = first.split(' ').collect();
    let mut rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let before = rig.trade();
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    let mut ledger: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let trade = ledger["trades"][0].as_object_mut().unwrap();
    let all = trade.len();
    trade.retain(|name, _| first.contains(&name.as_str()));
    assert_eq!(trade.len(), first.len());
    assert!(all > first.len());
    fs::write(&path, ledger.to_string()).unwrap();

    (rig.store, rig.desk) = load(rig.dir.path());
    assert!(!rig.desk.halted.is_up() && !rig.desk.ledger().was_reset());
    let loaded = CopiedTrade {
        leverage: before.leverage,
        weex_maintenance_margin_pct: before.weex_maintenance_margin_pct,
        read_since_start: true,
        read_at_ms: before.read_at_ms,
        stop_confirmed_at_ms: before.stop_confirmed_at_ms,
        ..rig.trade()
    };
    assert_eq!(loaded, before);
    assert!(rig.trader().pass().await);
    assert!(rig.trade().status().protected);
    let close = reply("2", Action::ClosePartial(d("50")));
    assert_eq!(rig.applied(&close).await, []);
    assert!(rig.trade().remaining < before.remaining);
}

#[tokio::test]
async fn a_restart_reconciles_before_it_accepts_an_open() {
    let mut rig = Rig::new(|_| {}).await;
    // Crash right after the order was sent: executed, answer never recorded.
    rig.fake().place.push_back(Place::LoseReply);
    rig.accepted(&market("1")).await;
    let mut trade = rig.trade();
    trade.legs[0].state = LegState::Sent;
    trade.legs[0].order_id = None;
    trade.legs[0].filled = Decimal::ZERO;
    trade.remaining = Decimal::ZERO;
    trade.position_id = None;
    assert!(rig.trader().save(&trade));

    let (store, desk) = load(rig.dir.path());
    (rig.store, rig.desk) = (store, desk);
    assert!(!rig.desk.halted.is_up());
    assert_eq!(
        rig.open(&market("2")).await,
        Err(BrokerError::NotReconciled)
    );
    assert!(rig.trader().pass().await);
    assert!(rig.desk.is_reconciled());
    let trade = rig.trade();
    assert_eq!(trade.legs[0].state, LegState::Done);
    assert!(trade.protected_qty == trade.filled() && trade.filled() > Decimal::ZERO);
    assert_eq!(rig.count("POST order"), 1);
}

#[tokio::test]
async fn a_corrupt_or_missing_ledger_starts_halted() {
    let rig = Rig::new(|_| {}).await;
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::write(&path, b"{\"schema_version\":1}").unwrap();
    let (store, desk) = load(rig.dir.path());
    assert!(desk.halted.is_up() && desk.ledger().was_reset());
    assert!(lock(&store).simulation.state().halt.halted);
    assert!(rig
        .dir
        .path()
        .join("ledger-simulation.json.corrupt")
        .exists());
    fs::remove_file(&path).unwrap();
    assert!(load(rig.dir.path()).1.ledger().was_reset());
    assert!(!load(rig.dir.path()).1.ledger().was_reset());
}

/// Newer writes, older starts, newer starts again.
#[tokio::test]
async fn a_ledger_that_is_too_new_is_kept_for_the_newer_broker() {
    let mut rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.passes(2).await;
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    let ours = fs::read(&path).unwrap();
    let mut newer: Value = serde_json::from_slice(&ours).unwrap();
    assert_eq!(newer["requires"], json!([]));
    newer["requires"] = json!(["hedges"]);
    newer["trades"][0]["hedge"] = json!({"quantity": "0.01"});
    let newer = newer.to_string();
    fs::write(&path, &newer).unwrap();
    let held = rig.fake().positions.clone();
    let calls = rig.fake().log.len();

    let uid = unsafe { libc::geteuid() };
    let (store, desk) = load(rig.dir.path());
    let mut state = store.into_inner().unwrap();
    let env = Environment::Production;
    let production = Desk::open(rig.dir.path(), uid, env, &mut state, whole_now()).unwrap();
    let broker = Arc::new(Broker {
        store: Mutex::new(state),
        keys: Some(device().2),
        clients: Clients {
            simulation: Some(rig.client),
            ..creds::build_clients(None, false)
        },
        live_enabled: false,
        core_uid: uid,
        simulation: desk,
        production,
        requests: Default::default(),
    });
    let ask = async |request: BrokerRequest| -> Value {
        let broker = broker.clone();
        let answer = tokio::task::spawn_blocking(move || {
            server::execute(&broker, request, OffsetDateTime::now_utc())
        });
        let line = answer.await.unwrap().unwrap_or_else(server::error_line);
        serde_json::from_slice(&line).unwrap()
    };
    let status = ask(BrokerRequest::Status {}).await["ok"].clone();
    let issues = status["issues"].as_array().unwrap();
    assert!(issues.contains(&"ledger_too_new".into()), "{issues:?}");
    assert!(!broker.simulation.ledger().was_reset());
    let simulation = &status["simulation"];
    for (field, value) in [
        ("ledger_too_new", true),
        ("halted", true),
        ("available", false),
        ("reconciled", false),
    ] {
        assert_eq!(simulation[field], value, "{field}");
    }
    assert!(status["production"].get("ledger_too_new").is_none());

    let (key, device_id, _) = device();
    let resume = ResumeGrant {
        environment: Environment::Simulation,
        expected_state_sha256: simulation["halt_sha256"].as_str().unwrap().into(),
    };
    for request in [
        BrokerRequest::Open {
            request: Box::new(market("2")),
        },
        BrokerRequest::Followup {
            request: Box::new(reply("3", Action::CloseAll)),
        },
        BrokerRequest::Release {
            request: Box::new(release_request(None)),
        },
        BrokerRequest::Resume {
            signed: sign(&key, device_id, resume, whole_now()),
        },
        BrokerRequest::Trade {
            strategy_id: strategy(),
            environment: Environment::Simulation,
            message_id: "1".to_string().try_into().unwrap(),
            followup_id: None,
        },
    ] {
        let kind = request.kind();
        let refused = json!({"error": {"code": "ledger_too_new"}});
        assert_eq!(ask(request).await, refused, "{kind}");
    }
    let halt = BrokerRequest::Halt {
        flatten: true,
        environment: Some(Environment::Simulation),
    };
    let halted = ask(halt).await["ok"]["simulation"].clone();
    let expected =
        json!({"halted": true, "flatten_pending": true, "persisted": true, "ledger_too_new": true});
    assert_eq!(halted, expected);
    for _ in 0..3 {
        broker.pass(Environment::Simulation).await;
        broker.cancel_unwanted(Environment::Simulation).await;
    }
    let status = ask(BrokerRequest::Status {}).await["ok"]["simulation"].clone();
    assert_eq!(
        (&status["flatten_pending"], &status["reconciled"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), newer);
    {
        let fake = rig.fake.lock().unwrap();
        assert_eq!((&fake.positions, fake.log.len()), (&held, calls));
    }

    // The newer one knows what `hedges` means; here that is this one again.
    fs::write(&path, &ours).unwrap();
    let broker = Arc::into_inner(broker).unwrap();
    rig.client = broker.clients.simulation.unwrap();
    (rig.store, rig.desk) = load(rig.dir.path());
    assert!(!rig.desk.ledger_too_new && rig.desk.halted.is_up());
    assert!(rig.trade().is_open() && rig.trade().status().protected);
    // The flatten that the older one could not carry out.
    let trade = rig.until_closed().await;
    assert_eq!(trade.message_id.as_str(), "1");
    assert!(rig.fake().positions.is_empty());
}

impl Rig {
    /// The state file with what only a newer broker knows, in the mandate and
    /// around the signers.
    fn with_newer_mandate(&self) {
        let path = self.dir.path().join("state-simulation.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        state["strategies"]["alpha"]["mandate"]["trailing_stop_pct"] = json!("1");
        state["strategies"]["alpha"]["countersigner"] = json!({});
        state["halt"]["countersigner"] = json!({});
        fs::write(&path, state.to_string()).unwrap();
    }
}

#[tokio::test]
async fn a_pending_flatten_survives_an_older_broker() {
    let mut rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.passes(2).await;
    rig.halt(true);
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    let ours = fs::read(&path).unwrap();
    let mut newer: Value = serde_json::from_slice(&ours).unwrap();
    newer["requires"] = json!(["hedges"]);
    fs::write(&path, newer.to_string()).unwrap();
    rig.with_newer_mandate();

    (rig.store, rig.desk) = load(rig.dir.path());
    {
        let store = lock(&rig.store);
        assert!(store.simulation.was_reset() && rig.desk.ledger_too_new);
        let halt = store.simulation.halt_state();
        assert!(halt.halted && halt.flatten_pending);
    }

    // The newer one again.
    fs::write(&path, &ours).unwrap();
    (rig.store, rig.desk) = load(rig.dir.path());
    assert!(!lock(&rig.store).simulation.was_reset());
    rig.until_closed().await;
    assert!(rig.fake().positions.is_empty());
}

#[tokio::test]
async fn a_trade_is_followed_after_its_mandate_is_gone() {
    let mut rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.passes(2).await;
    rig.with_newer_mandate();
    (rig.store, rig.desk) = load(rig.dir.path());
    rig.passes(2).await;
    rig.assert_covered();
    assert!(!lock(&rig.store).simulation.halt_state().flatten_pending);

    let unknown = Some(BrokerError::UnknownStrategy);
    assert_eq!(rig.open(&market("2")).await.err(), unknown);
    let mut other = reply("3", Action::CloseAll);
    other.strategy_id = StrategyId::try_from("beta".to_string()).unwrap();
    assert_eq!(rig.follow(&other).await.err(), unknown);

    let stop = reply("4", Action::UpdateSl(d("49500")));
    assert_eq!(rig.applied(&stop).await, []);
    assert_eq!(rig.trade().stop_loss, d("49500"));
    assert_eq!(rig.applied(&reply("5", Action::CloseAll)).await, []);
    rig.until_closed().await;
    assert!(rig.fake().positions.is_empty());
    assert_eq!(rig.count("POST order"), 1);
}

#[tokio::test]
async fn fields_of_a_newer_broker_that_only_inform_are_left_out() {
    let mut rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    let read = |path: &Path| -> Value { serde_json::from_slice(&fs::read(path).unwrap()).unwrap() };
    let mut newer = read(&path);
    newer["trades"][0]["colour"] = "red".into();
    newer["trades"][0]["legs"][0]["venue"] = "x".into();
    fs::write(&path, newer.to_string()).unwrap();

    (rig.store, rig.desk) = load(rig.dir.path());
    assert!(rig.desk.ledger().had_newer_fields() && !rig.desk.halted.is_up());
    assert_eq!(read(&path.with_extension("json.newer")), newer);
    rig.passes(1).await;
    assert!(rig.trade().status().protected);
    let close = reply("2", Action::CloseAll);
    assert_eq!(rig.applied(&close).await, []);
    rig.until_closed().await;
    assert!(read(&path)["trades"][0].get("colour").is_none());
    assert!(!load(rig.dir.path()).1.ledger().had_newer_fields());
    assert_eq!(read(&path.with_extension("json.newer")), newer);
}

/// An older broker leaves an unknown field out, which is only right when the
/// field merely informs. Two other changes need care as well, because an older
/// broker takes them for damage and sets the file aside, with the open trades:
/// removing a field that it requires, and relaxing a limit of `is_valid`, such
/// as more than `MAX_TRADES` trades. Raise `SCHEMA_VERSION` for those. This
/// test does not see a field with `skip_serializing_if` unless it is set here.
#[test]
fn every_field_of_the_ledger_is_listed_here() {
    let mut trade = trade_of();
    trade.ended_by_owner = Some(ReleaseProof::SeenOnWeex);
    trade.take_profits.push(TakeProfit {
        client_algo_id: "jc2".into(),
        trigger_price: d("51000"),
        quantity: d("1"),
        sent: true,
        confirmed: true,
    });
    let trade = serde_json::to_value(&trade).unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let (_, desk) = load(dir.path());
    let ledger = serde_json::to_value(desk.ledger().ledger()).unwrap();
    let names = |value: &Value| -> Vec<String> {
        let mut names: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
        names.sort();
        names
    };
    for (what, value, listed) in [
        (
            "Ledger",
            &ledger,
            "complete_since_ms disabled requires schema_version trades",
        ),
        (
            "CopiedTrade",
            &trade,
            "absent_since_ms cancel_entries close_attempts closed_at_ms edited_at_ms \
             ended_by_owner excess_since_ms exits fill_since_ms followups foreign \
             gone_qty held_qty issue late_stop legs leverage message_id new_stop \
             old_stops opened_at_ms own_qty phase position_id posted_at_ms protected_qty \
             realized_pnl remaining risk side stop_attempts stop_loss strategy \
             strategy_id symbol take_profits taker_fee tp1 tp1_moves tp_planned_qty tps \
             weex_maintenance_margin_pct",
        ),
        (
            "Leg",
            &trade["legs"][0],
            "avg_price cancel_answered_ms client_order_id created_ms filled \
             final_since_ms immediate order_id price quantity sent_at_ms state \
             unread_since_ms",
        ),
        (
            "TakeProfit",
            &trade["take_profits"][0],
            "client_algo_id confirmed quantity sent trigger_price",
        ),
        (
            "Strategy",
            &trade["strategy"],
            "entry_mode tp1_moves_sl_to_entry tp_allocation_pct trim_some",
        ),
    ] {
        let listed: Vec<_> = listed.split_whitespace().collect();
        assert_eq!(
            names(value),
            listed,
            "{what} changed: decide whether this needs a name in Ledger::required(). \
             Without one an older broker leaves a new field out and goes on."
        );
    }
}

/// Only what says so itself is too new: the rest starts empty.
#[tokio::test]
async fn a_damaged_ledger_does_not_count_as_too_new() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    let good: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut newer_strategy = good["trades"][0]["strategy"].clone();
    newer_strategy["trailing_stop_pct"] = json!("1");
    for (place, value, too_new) in [
        ("/schema_version", json!(2), true),
        ("/schema_version", json!(0), false),
        ("/schema_version", json!("2"), false),
        ("/requires", json!(["hedges"]), true),
        ("/requires", json!([ENDED_BY_OWNER, "hedges"]), true),
        ("/requires", json!("hedges"), false),
        ("/requires", json!([""]), false),
        ("/requires", json!([7]), false),
        ("/trades/0/phase", json!("hedging"), true),
        ("/trades/0/phase", json!(""), false),
        ("/trades/0/phase", json!("op\u{0}n"), false),
        ("/trades/0/phase", Value::Null, false),
        ("/trades/0/legs/0/state", json!("parked"), true),
        ("/trades/0/legs/0/state", json!(3), false),
        ("/trades/0/issue", json!("hedge_failed"), true),
        ("/trades/0/remaining", json!("-1"), false),
        ("/trades/0/stop_loss", json!("low"), false),
        ("/trades/0/legs", json!([]), false),
        ("/trades", json!({}), false),
        ("/disabled", json!({"alpha": "hedge_failed"}), true),
        ("/trades/0/strategy/entry_mode", json!("ladder"), true),
        ("/trades/0/strategy/entry_mode", json!(1), false),
        ("/trades/0/strategy/trim_some", json!("half"), true),
        ("/trades/0/strategy/trim_some", Value::Null, false),
        ("/trades/0/strategy", newer_strategy, true),
        ("/trades/0/strategy", json!({}), false),
    ] {
        let mut raw = good.clone();
        *raw.pointer_mut(place).unwrap() = value.clone();
        let written = raw.to_string();
        fs::write(&path, &written).unwrap();
        let (_, desk) = load(rig.dir.path());
        let ledger = desk.ledger();
        let what = format!("{place} {value}");
        assert!(desk.halted.is_up(), "{what}");
        assert_eq!(ledger.is_too_new(), too_new, "{what}");
        assert_eq!(ledger.was_reset(), !too_new, "{what}");
        let kept = fs::read_to_string(&path).unwrap() == written;
        assert_eq!(kept, too_new, "{what}");
    }
    // Cut off halfway, or not JSON at all.
    let text = good.to_string();
    for raw in [&text[..text.len() / 2], "", "null", "[]"] {
        fs::write(&path, raw).unwrap();
        let (_, desk) = load(rig.dir.path());
        assert!(desk.ledger().was_reset() && !desk.ledger_too_new, "{raw}");
    }
}

#[tokio::test]
async fn no_order_goes_out_when_the_ledger_cannot_be_written() {
    if unsafe { libc::geteuid() } == 0 {
        return; // root ignores the directory mode
    }
    let rig = Rig::new(|_| {}).await;
    let mode = |mode| fs::set_permissions(rig.dir.path(), fs::Permissions::from_mode(mode));
    mode(0o500).unwrap();
    rig.accepted(&market("1")).await;
    mode(0o700).unwrap();
    assert_eq!(rig.count("POST order"), 0);
    assert!(rig.desk.halted.is_up());
}

#[tokio::test]
async fn losses_count_towards_the_limits_and_the_weekly_one_disables() {
    // 1 % per trade; the first loss reaches the weekly limit.
    let rig = Rig::new(|mandate| {
        mandate.daily_loss_pct = Decimal::ONE;
        mandate.weekly_loss_pct = Decimal::ONE;
    })
    .await;
    rig.accepted(&market("1")).await;
    let id = rig.trade().position_id.unwrap();
    rig.fake().exit(id, d("47000"));
    let trade = rig.until_closed().await;
    let filled = trade.filled();
    let fees = d("0.0006") * (d("50000") + d("47000")) * filled;
    assert_eq!(trade.realized_pnl, Some(d("-3000") * filled - fees));
    assert!(!rig.enabled());
    assert_eq!(rig.disabled_reason(), Some(AutoDisable::WeeklyLimit));
    let ledger = rig.desk.ledger();
    let later = |ms: u64| {
        ledger
            .ledger()
            .risk_state(false, d("10000"), d("10000"), clock_ms() + ms)
            .unwrap()
    };
    assert_eq!(later(0).consecutive_losses, 1);
    assert_eq!(later(0).trades_today, 1);
    assert!(later(0).realized_pnl_today < Decimal::ZERO);
    assert_eq!(later(86_400_000 + 1).realized_pnl_today, Decimal::ZERO);
    assert!(later(86_400_000 + 1).realized_pnl_week < Decimal::ZERO);
}

#[tokio::test]
async fn an_exit_that_is_not_found_books_the_full_risk() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.fake().positions.clear();
    let trade = rig.until_closed().await;
    assert_eq!(trade.issue, Some(TradeIssue::PnlEstimated));
    assert_eq!(trade.realized_pnl, Some(-trade.risk));
}

#[tokio::test]
async fn old_closed_trades_move_to_the_archive() {
    let rig = Rig::new(|_| {}).await;
    rig.fake().place.push_back(Place::Reject);
    rig.accepted(&market("1")).await;
    let mut ledger = rig.desk.ledger();
    let since = ledger.ledger().complete_since_ms();
    ledger.archive(clock_ms() + 7 * 86_400_000);
    assert_eq!(ledger.ledger().trades.len(), 1);
    assert_eq!(ledger.ledger().complete_since_ms(), since);
    let closed = ledger.ledger().trades[0].closed_at_ms.unwrap();
    ledger.archive(clock_ms() + 9 * 86_400_000);
    assert!(ledger.ledger().trades.is_empty());
    // Its absence does not say that it never opened.
    assert!(closed > since);
    assert_eq!(ledger.ledger().complete_since_ms(), closed);
    // The clock was set back while this one was open.
    let mut trade = trade_of();
    trade.phase = TradePhase::Closed;
    (trade.opened_at_ms, trade.closed_at_ms) = (closed + 5_000, Some(closed + 1));
    ledger.update(|l| l.trades.push(trade)).unwrap();
    ledger.archive(clock_ms() + 9 * 86_400_000);
    assert_eq!(ledger.ledger().complete_since_ms(), closed + 5_000);
    let archive = rig.dir.path().join("archive-simulation.jsonl");
    let lines = fs::read_to_string(archive).unwrap();
    assert_eq!(lines.lines().count(), 2);
    let first = lines.lines().next().unwrap();
    let trade: CopiedTrade = serde_json::from_str(first).unwrap();
    assert_eq!(trade.key(), "alpha:1");
}

#[tokio::test]
async fn the_watchdog_runs_when_woken_and_stops() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    rig.halt(true);
    let trader = rig.trader();
    let stop = async {
        while rig.trade().is_open() {
            tokio::time::sleep(TIMING.tick).await;
        }
        rig.desk.stop();
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(rig.desk.watch(|| trader.pass()), stop)
    })
    .await
    .unwrap();
    assert!(rig.fake().positions.is_empty());
}

/// The whole service: socket, dispatch, blocking bridge and watchdogs.
#[tokio::test]
async fn open_and_flatten_over_the_socket() {
    let rig = Rig::new(|_| {}).await;
    let uid = unsafe { libc::geteuid() };
    let Rig {
        dir,
        fake,
        store,
        desk,
        client,
    } = rig;
    let production = {
        let mut store = lock(&store);
        let now = whole_now();
        Desk::open(dir.path(), uid, Environment::Production, &mut store, now).unwrap()
    };
    let broker = Arc::new(crate::server::Broker {
        store,
        keys: Some(device().2),
        clients: crate::creds::Clients {
            simulation: Some(client),
            production: None,
            present: crate::PerEnvironment::default(),
        },
        live_enabled: false,
        core_uid: uid,
        simulation: desk,
        production,
        requests: Default::default(),
    });
    let socket = dir.path().join("broker.sock");
    let listener = crate::server::bind(&socket).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let served = tokio::spawn(crate::server::serve(listener, broker, async {
        let _ = stopped.await;
    }));
    let ask = |request: Value| {
        let socket = socket.clone();
        async move {
            let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
            let line = format!("{request}\n");
            stream.write_all(line.as_bytes()).await.unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).await.unwrap();
            serde_json::from_slice::<Value>(&reply).unwrap()["ok"].clone()
        }
    };
    let request = serde_json::to_value(market("1")).unwrap();
    let opened = ask(json!({"kind": "open", "request": request})).await;
    assert_eq!(opened["result"], "accepted", "{opened}");
    assert_eq!(opened["trade"]["protected"], true);
    let mut request = serde_json::to_value(reply("2", Action::ClosePartial(d("50")))).unwrap();
    let followed = ask(json!({"kind": "followup", "request": request})).await;
    assert_eq!(followed["result"], "applied", "{followed}");
    assert_eq!(followed["skipped"], json!([]));
    assert_ne!(followed["trade"]["remaining"], followed["trade"]["filled"]);

    let mandate =
        |id: &str| json!({"kind": "mandate", "strategy_id": id, "environment": "simulation"});
    let stored = ask(mandate("alpha")).await["mandate"].clone();
    assert_eq!(stored["instruments"], json!(["BTCUSDT"]));
    assert!(serde_json::from_value::<Mandate>(stored).is_ok());
    assert_eq!(
        ask(mandate("other")).await,
        json!({"mandate": null, "mandate_sha256": NO_STATE})
    );
    // Only what can be copied.
    let symbols = ask(json!({"kind": "symbols", "environment": "simulation"})).await;
    assert_eq!(
        symbols,
        json!({"symbols": [{
            "symbol": "BTCUSDT", "price_precision": 1, "quantity_precision": 4,
            "min_order_size": "0.0001", "max_order_size": "100", "max_position_size": null,
            "max_leverage": 100, "taker_fee": "0.0006",
        }]})
    );
    let trade = |environment: &str| {
        json!({"kind": "trade", "strategy_id": "alpha", "environment": environment,
            "message_id": "1"})
    };
    let known = ask(trade("simulation")).await;
    assert_eq!(known["running"], false);
    assert_eq!(known["trade"]["phase"], "open");
    // The other environment knows nothing of it, and needs no client.
    let mut unknown = ask(trade("production")).await;
    assert!(unknown["ledger_since_ms"].take().as_u64().unwrap() <= clock_ms());
    let nothing = json!({"trade": null, "running": false, "ledger_since_ms": null,
        "followup_handled": false});
    assert_eq!(unknown, nothing);

    // A slow list keeps out only another list, however many ask for it.
    fake.lock().unwrap().slow = Some("exchangeInfo");
    let list = json!({"kind": "symbols", "environment": "simulation"});
    let cancel = serde_json::to_value(reply("cancel", Action::Cancel)).unwrap();
    let cancel = json!({"kind": "followup", "request": cancel});
    let later = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let busy = tokio::join!(ask(list.clone()), ask(list.clone()), ask(list.clone()));
        fake.lock().unwrap().slow = None;
        (busy, ask(cancel).await)
    };
    let (slow, (busy, cancelled)) = tokio::join!(ask(list.clone()), later);
    assert_eq!(slow["symbols"].as_array().unwrap().len(), 1);
    assert_eq!(busy, (Value::Null, Value::Null, Value::Null));
    assert_eq!(cancelled["result"], "applied");

    let account = ask(json!({"kind": "status"})).await["simulation"]["account"].clone();
    assert_eq!(account["balance"]["equity"], "10000");
    assert_eq!(account["daily_used"], account["weekly_used"]);
    assert!(d(account["daily_used"].as_str().unwrap()) > Decimal::ZERO);

    let repeated = ask(json!({"kind": "followup", "request": request})).await;
    assert_eq!(repeated, json!({"result": "duplicate"}));
    request["message_id"] = json!("3");
    request["actions"] = json!([{"update_sl": "48000"}]);
    let loosened = ask(json!({"kind": "followup", "request": request})).await;
    assert_eq!(
        loosened["skipped"],
        json!([{"action": {"update_sl": "48000"}, "reason": "risk_increasing"}])
    );
    let halted = ask(json!({"kind": "halt", "flatten": true})).await;
    assert_eq!(halted["simulation"]["flatten_pending"], true);
    let status = loop {
        let status = ask(json!({"kind": "status"})).await;
        if status["simulation"]["flatten_pending"] == false {
            break status;
        }
        tokio::time::sleep(TIMING.tick).await;
    };
    assert_eq!(status["simulation"]["trades"][0]["phase"], "closed");
    assert_eq!(status["simulation"]["halted"], true);
    assert!(fake.lock().unwrap().positions.is_empty());
    stop.send(()).unwrap();
    served.await.unwrap().unwrap();
}

// ---- a halt while the broker is stuck ----

/// The broker over its socket, with entry 1 of a range filled and entry 2
/// resting.
struct Served {
    dir: tempfile::TempDir,
    fake: Arc<Mutex<Fake>>,
    broker: Arc<Broker>,
    /// The uid that the next connections come from.
    peer: Arc<std::sync::atomic::AtomicU32>,
    stop: tokio::sync::oneshot::Sender<()>,
    service: tokio::task::JoinHandle<std::io::Result<()>>,
}

const CORE: u32 = 4321;
const ROOT: u32 = 0;

impl Served {
    async fn new(tick: Duration) -> Self {
        let rig = Rig::new(|_| {}).await;
        rig.accepted(&range("1")).await;
        let first = rig.trade().legs[0].quantity;
        rig.fake().fill_order(0, first);
        rig.passes(2).await;
        let Rig {
            dir,
            fake,
            store,
            mut desk,
            client,
        } = rig;
        desk.timing.tick = tick;
        let uid = unsafe { libc::geteuid() };
        let mut store = store.into_inner().unwrap();
        let env = Environment::Production;
        let mut production = Desk::open(dir.path(), uid, env, &mut store, whole_now()).unwrap();
        production.timing = desk.timing;
        // So that a halt of it shows.
        let (key, device_id, keys) = device();
        let grant = ResumeGrant {
            environment: env,
            expected_state_sha256: hex::encode(store.production.state().halt_sha256()),
        };
        let signed = sign(&key, device_id, grant, whole_now());
        let resumed = store.production.resume(&signed, Some(&keys), whole_now());
        assert!(!resumed.unwrap().halted);
        let broker = Arc::new(Broker {
            store: Mutex::new(store),
            keys: None,
            clients: Clients {
                simulation: Some(client),
                ..creds::build_clients(None, false)
            },
            live_enabled: false,
            core_uid: CORE,
            simulation: desk,
            production,
            requests: Default::default(),
        });
        let listener = tokio::net::UnixListener::bind(dir.path().join("socket")).unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let peer = Arc::new(std::sync::atomic::AtomicU32::new(CORE));
        let from = peer.clone();
        let service = tokio::spawn(server::serve_peers(
            listener,
            broker.clone(),
            async {
                let _ = stopped.await;
            },
            move |_| Some(from.load(Ordering::SeqCst)),
        ));
        // Past the round at the start.
        tokio::time::sleep(Duration::from_millis(200)).await;
        Self {
            dir,
            fake,
            broker,
            peer,
            stop,
            service,
        }
    }

    /// Returns once the broker has accepted the connection.
    async fn connect(&self, peer: u32, request: &str) -> tokio::net::UnixStream {
        self.peer.store(peer, Ordering::SeqCst);
        let socket = self.dir.path().join("socket");
        let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        // The accept loop shares this thread.
        tokio::time::sleep(Duration::from_millis(20)).await;
        stream
    }

    async fn ask(&self, peer: u32, request: &str) -> Value {
        let mut stream = self.connect(peer, request).await;
        let mut line = Vec::new();
        let read = stream.read_to_end(&mut line);
        let read = tokio::time::timeout(Duration::from_secs(2), read).await;
        // A connection refused unread ends in a reset, after the answer.
        let _ = read.expect("no answer");
        serde_json::from_slice(&line).unwrap()
    }

    fn resting(&self) -> bool {
        self.fake.lock().unwrap().orders.iter().any(Fake::is_open)
    }

    fn positions(&self) -> usize {
        self.fake.lock().unwrap().positions.len()
    }

    async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let wait = async {
            while !done(self) {
                tokio::time::sleep(TIMING.poll).await;
            }
        };
        let waited = tokio::time::timeout(Duration::from_secs(5), wait).await;
        waited.unwrap_or_else(|_| panic!("not in time: {what}"));
    }

    fn state(&self, environment: Environment) -> crate::HaltState {
        let mut store = lock(&self.broker.store);
        store.env_mut(environment).halt_state()
    }
}

/// Holds a lock of the broker, as a write to a stuck disk would.
fn stuck(
    broker: &Arc<Broker>,
    hold: fn(&Broker, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>),
) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let (release, released) = std::sync::mpsc::channel();
    let (held, holding) = std::sync::mpsc::channel();
    let broker = broker.clone();
    let thread = std::thread::spawn(move || hold(&broker, released, held));
    holding.recv().unwrap();
    (release, thread)
}

fn halt_line(environment: Option<Environment>, flatten: bool) -> String {
    let request = BrokerRequest::Halt {
        flatten,
        environment,
    };
    serde_json::to_string(&request).unwrap() + "\n"
}

const MANDATE: &str =
    "{\"kind\":\"mandate\",\"strategy_id\":\"alpha\",\"environment\":\"simulation\"}\n";
const STATUS: &str = "{\"kind\":\"status\"}\n";

#[tokio::test]
async fn a_halt_works_while_every_request_is_stuck() {
    let (simulation, production) = (Environment::Simulation, Environment::Production);
    for peer in [CORE, ROOT] {
        for (asked, other) in [(simulation, production), (production, simulation)] {
            for flatten in [false, true] {
                let case = format!("{peer} {asked:?} flatten={flatten}");
                let served = Served::new(TIMING.tick).await;
                let broker = &served.broker;
                let (release, thread) = stuck(broker, |broker, released, held| {
                    let _store = lock(&broker.store);
                    held.send(()).unwrap();
                    let _ = released.recv();
                });
                let mut waiting = Vec::new();
                for _ in 0..8 {
                    waiting.push(served.connect(CORE, MANDATE).await);
                }
                waiting.push(served.connect(ROOT, STATUS).await);
                let busy = json!({"error": {"code": "busy"}});
                assert_eq!(served.ask(CORE, MANDATE).await, busy);
                assert_eq!(served.ask(ROOT, STATUS).await, busy);
                // Takes the slot that is kept for halts.
                let line = halt_line(Some(asked), false);
                waiting.push(served.connect(CORE, &line).await);

                let line = halt_line(Some(asked), flatten);
                let answer = served.ask(peer, &line).await["ok"].clone();
                let desk = |environment| match environment {
                    Environment::Simulation => &broker.simulation,
                    Environment::Production => &broker.production,
                };
                assert!(desk(asked).halted.is_up(), "{case}");
                assert!(!desk(other).halted.is_up(), "{case}");
                let name = |environment| match environment {
                    Environment::Simulation => "simulation",
                    Environment::Production => "production",
                };
                let raised =
                    json!({"halted": true, "flatten_pending": flatten, "persisted": false});
                assert_eq!(answer[name(asked)], raised, "{case}");
                assert_eq!(answer[name(other)]["halted"], false, "{case}");
                if asked == simulation {
                    let what = format!("entries cancelled, {case}");
                    served.until(&what, |served| !served.resting()).await;
                }
                assert_eq!(served.positions(), 1, "{case}");

                release.send(()).unwrap();
                thread.join().unwrap();
                let what = format!("saved, {case}");
                served
                    .until(&what, |served| {
                        let state = served.state(asked);
                        state.halted && state.persisted && !state.flatten_pending
                    })
                    .await;
                let closed = flatten && asked == simulation;
                let what = format!("flatten, {case}");
                served
                    .until(&what, |served| (served.positions() == 0) == closed)
                    .await;
                assert_eq!(served.resting(), asked == production, "{case}");
                assert!(!served.state(other).halted, "{case}");
                drop(waiting);
                served.stop.send(()).unwrap();
                served.service.await.unwrap().unwrap();
                let (store, _desk) = load(served.dir.path());
                let halted = lock(&store).env_mut(asked).state().halt.halted;
                assert!(halted, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn a_slot_is_kept_for_a_halt() {
    let served = Served::new(TIMING.tick).await;
    // These wait for the ledger, so the state can still be written.
    let (release, thread) = stuck(&served.broker, |broker, released, held| {
        let _ledger = broker.simulation.ledger();
        held.send(()).unwrap();
        let _ = released.recv();
    });
    let trade = "{\"kind\":\"trade\",\"strategy_id\":\"alpha\",\
        \"environment\":\"simulation\",\"message_id\":\"1\"}\n";
    let mut waiting = Vec::new();
    for _ in 0..8 {
        waiting.push(served.connect(CORE, trade).await);
    }
    let both = json!({"halted": true, "flatten_pending": true, "persisted": true});
    // Also a second time: the slot is free again.
    for _ in 0..2 {
        let answer = served.ask(CORE, &halt_line(None, true)).await["ok"].clone();
        assert_eq!(answer["simulation"], both);
        assert_eq!(answer["production"]["persisted"], true);
    }
    release.send(()).unwrap();
    thread.join().unwrap();
    served
        .until("flatten", |served| served.positions() == 0)
        .await;
}

#[tokio::test]
async fn a_flood_from_core_does_not_keep_root_out() {
    let served = Served::new(TIMING.tick).await;
    // None of them sends a request.
    let mut silent = Vec::new();
    for _ in 0..40 {
        silent.push(served.connect(CORE, "").await);
    }
    let busy = json!({"error": {"code": "busy"}});
    assert_eq!(served.ask(CORE, STATUS).await, busy);
    let halted = json!({"halted": true, "flatten_pending": false, "persisted": true});
    assert_eq!(
        served.ask(ROOT, &halt_line(None, false)).await,
        json!({"ok": {"simulation": halted, "production": halted}})
    );
    served.until("cancel", |served| !served.resting()).await;
}

#[tokio::test]
async fn a_raised_halt_is_saved_at_shutdown() {
    let served = Served::new(Duration::from_secs(60)).await;
    // Without a wake: no round runs any more.
    served.broker.simulation.halted.raise(true);
    served.stop.send(()).unwrap();
    served.service.await.unwrap().unwrap();
    let (store, _desk) = load(served.dir.path());
    let halt = lock(&store).simulation.state().halt;
    assert!(halt.halted && halt.flatten_pending);
}

#[tokio::test]
async fn a_peer_that_may_not_halt_raises_nothing() {
    let served = Served::new(TIMING.tick).await;
    served.connect(CORE + 1, &halt_line(None, true)).await;
    assert!(!served.broker.simulation.halted.is_up() && served.resting());
}

// ---- release ----

fn release_request(confirm: Option<String>) -> ReleaseRequest {
    ReleaseRequest {
        environment: Environment::Simulation,
        strategy_id: strategy(),
        message_id: "1".to_string().try_into().unwrap(),
        symbol: None,
        side: None,
        stated: false,
        confirm,
    }
}

// ---- signers ----

fn pinned(device_id: uuid::Uuid, key: &[u8; 32]) -> PinnedKeys {
    PinnedKeys::parse(format!("{device_id} {}\n", hex::encode(key)).as_bytes()).unwrap()
}

impl Rig {
    /// A start of the broker with this list of devices.
    fn starts_with(&mut self, keys: Option<&PinnedKeys>) {
        (self.store, self.desk) = load(self.dir.path());
        let mut store = lock(&self.store);
        self.desk
            .check_signers(&mut store.simulation, keys, whole_now());
    }

    fn state(&self) -> crate::state::State {
        lock(&self.store).simulation.state().clone()
    }

    /// A position with a stop-loss, and an entry order that still waits.
    async fn half_filled() -> Self {
        let rig = Self::new(|_| {}).await;
        rig.accepted(&range("1")).await;
        let first = rig.trade().legs[0].quantity;
        rig.fake().fill_order(0, first);
        rig.passes(2).await;
        assert!(rig.trade().has_pending());
        rig
    }

    /// Nothing is closed, the entry order is gone, and a follow-up works.
    async fn is_only_followed(&self) {
        self.passes(3).await;
        self.trader().cancel_unwanted_entries().await;
        self.passes(1).await;
        assert_eq!(self.fake().orders[1]["status"], "CANCELED");
        self.assert_covered();
        let stop = d("49500");
        let moved = reply("2", Action::UpdateSl(stop));
        assert_eq!(self.applied(&moved).await, []);
        let trade = self.trade();
        assert!(trade.stop_loss == stop && trade.status().protected);
        assert!(!self.fake().unprotected);
        let reason = match lock(&self.store).simulation.are_signers_unknown() {
            true => BrokerError::TrustedKeysMissing,
            false => BrokerError::StrategyDisabled,
        };
        assert_eq!(self.open(&market("9")).await.err(), Some(reason));
    }
}

#[tokio::test]
async fn what_a_revoked_device_signed_allows_no_entry() {
    let (key, device_id, keys) = device();
    let own = *keys.get(device_id).unwrap();
    let other = pinned(uuid::Uuid::from_bytes([5; 16]), &own);
    let replaced = pinned(device_id, &[7; 32]);
    for (list, signed_before) in [(&other, false), (&replaced, false), (&keys, true)] {
        let mut rig = Rig::half_filled().await;
        if signed_before {
            // A state from before the signer was stored.
            let path = rig.dir.path().join("state-simulation.json");
            let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let halt = state["halt"].as_object_mut().unwrap();
            assert!(halt.remove("resumed_by").is_some());
            let record = state["strategies"]["alpha"].as_object_mut().unwrap();
            assert!(record.remove("signer").is_some());
            fs::write(&path, state.to_string()).unwrap();
        }
        rig.starts_with(Some(list));
        assert!(!lock(&rig.store).simulation.was_reset());
        assert!(rig.desk.halted.is_up() && !rig.enabled());
        let halt = rig.state().halt;
        assert!(halt.halted && !halt.flatten_pending);
        assert_eq!(rig.disabled_reason(), Some(AutoDisable::SignerNotTrusted));
        rig.is_only_followed().await;

        // It is the same after the next start, also with the device back.
        let before = rig.state();
        rig.starts_with(Some(&keys));
        assert_eq!(rig.state(), before);
        assert!(!rig.enabled() && rig.desk.halted.is_up());

        // Signed again by a device that is trusted.
        let expected = hex::encode(record_sha256(before.strategies.get(&strategy())));
        let expires = clock_ms() + 86_400_000;
        let grant = mandate_grant("alpha", Environment::Simulation, expires, &expected);
        let signed = sign(&key, device_id, grant, whole_now());
        let now = whole_now();
        let mandate = lock(&rig.store)
            .simulation
            .set_mandate(&signed, Some(&keys), false, now);
        assert!(mandate.unwrap().enabled);
        rig.resume().unwrap();
        let before = rig.state();
        rig.starts_with(Some(&keys));
        assert_eq!(rig.state(), before);
        assert!(rig.enabled() && !rig.desk.halted.is_up());
    }
}

#[tokio::test]
async fn without_a_device_list_nothing_opens_and_nothing_is_disabled() {
    let (.., keys) = device();
    for list in [None, Some(&PinnedKeys::default())] {
        let mut rig = Rig::half_filled().await;
        let before = rig.state();
        rig.starts_with(list);
        assert!(lock(&rig.store).simulation.are_signers_unknown());
        assert!(!rig.desk.halted.is_up());
        rig.is_only_followed().await;
        assert_eq!((rig.state(), rig.disabled_reason()), (before, None));
        // The broker itself can still disable the strategy.
        rig.starts_with(Some(&keys));
        assert!(rig.enabled());
        rig.starts_with(list);
        rig.trader()
            .auto_disable(&strategy(), AutoDisable::StopFailed);
        rig.starts_with(Some(&keys));
        assert!(!rig.enabled());
        assert_eq!(rig.disabled_reason(), Some(AutoDisable::StopFailed));
    }
}

#[tokio::test]
async fn the_status_says_that_a_signer_is_not_trusted() {
    use crate::Issue::SignerNotTrusted;
    let (.., keys) = device();
    for (list, shown) in [(keys, false), (pinned(uuid::Uuid::nil(), &[7; 32]), true)] {
        let mut rig = Rig::new(|_| {}).await;
        rig.starts_with(Some(&list));
        let uid = unsafe { libc::geteuid() };
        let mut store = rig.store.into_inner().unwrap();
        let env = Environment::Production;
        let production = Desk::open(rig.dir.path(), uid, env, &mut store, whole_now()).unwrap();
        let broker = Broker {
            store: Mutex::new(store),
            keys: Some(list),
            clients: creds::build_clients(None, false),
            live_enabled: false,
            core_uid: CORE,
            simulation: rig.desk,
            production,
            requests: Default::default(),
        };
        let status = broker.status();
        assert_eq!(status.issues.contains(&SignerNotTrusted), shown);
        assert_eq!(status.simulation.halted, shown);
        // The reason of a halt is gone once the owner halted himself.
        lock(&broker.store).simulation.halt(false, whole_now());
        assert!(!lock(&broker.store).simulation.is_halted_for_signer());
        assert_eq!(broker.status().issues.contains(&SignerNotTrusted), shown);
    }
}

impl Rig {
    fn asked(&self) -> release::Asked<'_> {
        release::Asked {
            store: &self.store,
            desk: &self.desk,
            client: Some(&self.client),
            has_key_files: true,
            running: false,
        }
    }

    /// A flatten that waits for an entry order that WEEX never ends. The
    /// position is gone already.
    async fn stuck() -> Self {
        let rig = Self::new(|_| {}).await;
        rig.accepted(&range("1")).await;
        let first = rig.trade().legs[0].quantity;
        rig.fake().fill_order(0, first);
        rig.passes(2).await;
        rig.fake().orders[1]["status"] = json!("CANCELING");
        rig.halt(true);
        rig.passes(3).await;
        tokio::time::sleep(TIMING.release_stuck).await;
        rig.passes(1).await;
        assert!(rig.trade().is_open() && rig.fake().positions.is_empty());
        // The broker tidies these up when a trade ends, so not here. The
        // owner has to cancel them on WEEX.
        let left = rig.release(&release_request(None)).await;
        assert_eq!(left.refusals, [ReleaseRefusal::OrderOpen]);
        assert!(left.seen.unwrap().conditional_orders > 0);
        rig.fake().algos.clear();
        rig
    }

    async fn release(&self, request: &ReleaseRequest) -> ReleaseReply {
        self.asked().release(request).await.unwrap()
    }

    /// Both requests, with the wait between them.
    async fn released(&self) -> ReleaseReply {
        let offer = self.release(&release_request(None)).await;
        assert_eq!(offer.refusals, []);
        tokio::time::sleep(TIMING.release_gap).await;
        self.release(&release_request(offer.code)).await
    }
}

#[tokio::test]
async fn the_owner_ends_a_stuck_trade() {
    let mut rig = Rig::stuck().await;
    let before = rig.trade();
    let sent = rig.fake().log.len();
    let offer = rig.release(&release_request(None)).await;
    assert!(!offer.released && offer.refusals.is_empty());
    assert_eq!(offer.proof, ReleaseProof::SeenOnWeex);
    assert_eq!(offer.assumed_loss, Some(before.risk));
    assert!(offer.orders[1].unresolved_since_ms.is_some());
    assert_eq!(rig.trade(), before, "the first request changes nothing");
    let confirm = release_request(offer.code);
    let soon = rig.release(&confirm).await;
    assert_eq!(soon.refusals, [ReleaseRefusal::TooSoon]);
    tokio::time::sleep(TIMING.release_gap).await;
    // As a pass in between does.
    let mut read = rig.trade();
    read.read_at_ms = Some(clock_ms());
    rig.desk.ledger().note_reads(&read);
    let done = rig.release(&confirm).await;
    assert!(done.released && done.refusals.is_empty(), "{done:?}");
    assert_eq!(rig.fake().log.len(), sent, "only reads");

    // An older broker would misread it.
    let path = rig.dir.path().join(ledger_file(Environment::Simulation));
    let written: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(written["requires"], json!([ENDED_BY_OWNER]));
    // Also after a restart.
    (rig.store, rig.desk) = load(rig.dir.path());
    let trade = rig.trade();
    assert_eq!(done.trade.as_deref(), Some(&trade.status()));
    assert_eq!(trade.phase, TradePhase::Closed);
    assert_eq!(trade.ended_by_owner, Some(ReleaseProof::SeenOnWeex));
    assert_eq!(trade.realized_pnl, Some(-trade.risk));
    assert!(!trade.status().entries_resting && !trade.status().reconciling);
    assert!(rig.trader().pass().await);
    assert_eq!(rig.fake().log.len(), sent, "its order is left alone");
    // The flatten ends, and only a device lifts the halt.
    assert!(rig.desk.halted.is_up());
    assert!(!rig.enabled());
    rig.resume().unwrap();
    let again = rig.open(&market("1")).await.unwrap();
    assert!(matches!(again, OpenReply::Duplicate { .. }));
    let again = rig.release(&release_request(None)).await;
    assert!(again.refusals.contains(&ReleaseRefusal::AlreadyClosed));
}

#[tokio::test]
async fn a_release_is_refused_while_anything_is_left() {
    let rig = Rig::stuck().await;
    let order = rig.fake().orders[0].clone();
    let position = (77, "SHORT".to_string(), d("1"), "BTCUSDT".to_string());
    for (expected, change) in [
        (
            ReleaseRefusal::PositionOpen,
            (|fake, position, _| fake.positions.push(position)) as fn(&mut Fake, _, Value),
        ),
        (ReleaseRefusal::OrderOpen, |fake, _, mut order| {
            order["status"] = json!("NEW");
            order["orderId"] = json!(900);
            order["clientOrderId"] = json!("owner");
            fake.orders.push(order);
        }),
        (ReleaseRefusal::OrderOpen, |fake, _, _| {
            fake.algos.push(json!({"algoId": 901, "symbol": "BTCUSDT"}));
        }),
        (ReleaseRefusal::Unreadable, |fake, _, _| {
            fake.fail = vec!["openOrders"];
        }),
    ] {
        // A code from before does not help.
        let code = rig.release(&release_request(None)).await.code;
        assert!(code.is_some());
        tokio::time::sleep(TIMING.release_gap).await;
        change(&mut rig.fake(), position.clone(), order.clone());
        let reply = rig.release(&release_request(code)).await;
        let is_unreadable = reply.refusals == [ReleaseRefusal::Unreadable];
        assert!(reply.refusals == [expected] || is_unreadable, "{reply:?}");
        assert!(rig.trade().is_open(), "{expected:?}");
        let mut fake = rig.fake();
        fake.positions.clear();
        fake.algos.clear();
        fake.orders.truncate(3);
        fake.fail.clear();
    }

    let asked = |change: fn(&mut ReleaseRequest)| {
        let mut request = release_request(None);
        change(&mut request);
        request
    };
    let other = asked(|r| r.symbol = Some("ETHUSDT".into()));
    let reply = rig.release(&other).await;
    assert_eq!(reply.refusals, [ReleaseRefusal::OtherSymbol]);
    let production = asked(|r| r.environment = Environment::Production);
    let reply = rig.release(&production).await;
    assert_eq!(reply.refusals, [ReleaseRefusal::SimulationOnly]);
    let busy = release::Asked {
        running: true,
        ..rig.asked()
    };
    let reply = busy.release(&release_request(None)).await.unwrap();
    assert_eq!(reply.refusals, [ReleaseRefusal::RequestRunning]);

    // A wrong code, one that is too old, and one from before a change.
    for case in 0..3 {
        let mut code = rig.release(&release_request(None)).await.code;
        tokio::time::sleep(TIMING.release_gap).await;
        match case {
            0 => code = Some("00000000".into()),
            1 => tokio::time::sleep(TIMING.release_valid).await,
            _ => {
                let mut trade = rig.trade();
                trade.close_attempts += 1;
                assert!(rig.trader().save(&trade));
            }
        }
        let reply = rig.release(&release_request(code)).await;
        assert_eq!(reply.refusals, [ReleaseRefusal::CodeNotValid], "{case}");
    }
    assert!(rig.trade().is_open());
}

#[tokio::test]
async fn a_trade_that_can_still_end_by_itself_is_not_released() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let reply = rig.release(&release_request(None)).await;
    for refusal in [
        ReleaseRefusal::NotHalted,
        ReleaseRefusal::PositionOpen,
        ReleaseRefusal::OrderOpen,
        ReleaseRefusal::NotStuck,
    ] {
        assert!(reply.refusals.contains(&refusal), "{reply:?}");
    }
    assert!(reply.code.is_none());
}

#[tokio::test]
async fn without_a_key_the_owners_word_ends_a_trade() {
    let rig = Rig::stuck().await;
    let without = |has_key_files| release::Asked {
        client: None,
        has_key_files,
        ..rig.asked()
    };
    let mut request = release_request(None);
    let reply = without(false).release(&request).await.unwrap();
    assert_eq!(reply.refusals, [ReleaseRefusal::NotStated]);
    request.stated = true;
    // A key that does not work is repaired or taken away first.
    let reply = without(true).release(&request).await.unwrap();
    assert_eq!(reply.refusals, [ReleaseRefusal::KeyConfigured]);
    let reply = without(false).release(&request).await.unwrap();
    assert_eq!((reply.seen, reply.proof), (None, ReleaseProof::OwnerStated));
    tokio::time::sleep(TIMING.release_gap).await;
    request.confirm = reply.code;
    assert!(without(false).release(&request).await.unwrap().released);
    let trade = rig.trade();
    assert_eq!(trade.ended_by_owner, Some(ReleaseProof::OwnerStated));
    assert_eq!(trade.realized_pnl, Some(-trade.risk));
    // And a flatten that waited for it ends, also without a key.
    assert!(pass_without_client(&rig.store, &rig.desk));
    assert!(rig.resume().is_ok());
}

#[tokio::test]
async fn a_trade_the_ledger_never_had_gets_a_closed_record() {
    let mut rig = Rig::new(|_| {}).await;
    rig.halt(false);
    let mut request = release_request(None);
    let unknown = rig.asked().release(&request).await;
    assert_eq!(unknown, Err(BrokerError::UnknownTrade));
    request.symbol = Some("BTCUSDT".into());
    request.side = Some(jarvis_copier_protocol::PositionSide::Short);
    let offer = rig.release(&request).await;
    assert_eq!(offer.refusals, []);
    assert!(offer.trade.is_none() && offer.assumed_loss.is_none());
    assert!(rig.desk.ledger().ledger().trades.is_empty());
    tokio::time::sleep(TIMING.release_gap).await;
    request.confirm = offer.code;
    assert!(rig.release(&request).await.released);
    (rig.store, rig.desk) = load(rig.dir.path());
    assert!(!rig.desk.ledger().was_reset(), "a valid ledger");
    let trade = rig.trade().status();
    assert_eq!(trade.phase, TradePhase::Closed);
    assert_eq!(trade.realized_pnl, Some(Decimal::ZERO));
    assert!(trade.ended_by_owner.is_some() && !trade.entries_resting);
    rig.passes(1).await;
    rig.resume().unwrap();
    let late = rig.open(&market("1")).await.unwrap();
    assert!(matches!(late, OpenReply::Duplicate { .. }));
    // Another signal on the symbol is free to open.
    rig.accepted(&market("2")).await;
    rig.passes(2).await;
    tokio::time::sleep(TIMING.balance).await;
    rig.passes(1).await;
    let first = rig.desk.ledger().ledger().trades[0].clone();
    assert_eq!(first.issue, Some(TradeIssue::OrderUnresolved));
}

#[tokio::test]
async fn what_appears_after_a_release_needs_the_owner() {
    for filled in [false, true] {
        let rig = Rig::stuck().await;
        assert!(rig.released().await.released);
        let sign_again = || {
            let (key, device_id, keys) = device();
            let hash = hex::encode(crate::state::record_sha256(
                lock(&rig.store)
                    .simulation
                    .state()
                    .strategies
                    .get(&strategy()),
            ));
            let expires = clock_ms() + 86_400_000;
            let grant = mandate_grant("alpha", Environment::Simulation, expires, &hash);
            let signed = sign(&key, device_id, grant, whole_now());
            let mut store = lock(&rig.store);
            let set = store
                .simulation
                .set_mandate(&signed, Some(&keys), false, whole_now());
            set.unwrap();
        };
        sign_again();
        rig.passes(2).await;
        rig.resume().unwrap();
        assert!(rig.enabled());
        if filled {
            rig.fake().orders[1]["status"] = json!("FILLED");
            rig.fake().orders[1]["executedQty"] = json!("0.01");
        } else {
            let position = (88, "LONG".to_string(), d("0.01"), "BTCUSDT".to_string());
            rig.fake().positions.push(position);
        }
        let sent = rig.fake().log.len();
        tokio::time::sleep(TIMING.balance).await;
        rig.passes(1).await;
        assert_eq!(rig.trade().issue, Some(TradeIssue::AppearedAfterRelease));
        assert_eq!(rig.disabled_reason(), Some(AutoDisable::OrderUnresolved));
        assert!(!rig.trade().is_open());
        assert_eq!(rig.fake().log.len(), sent, "the broker leaves it alone");
        if !filled {
            sign_again();
            let refused = rig.open(&market("2")).await;
            assert_eq!(refused, Err(BrokerError::SymbolInUse));
            rig.fake().positions.clear();
            tokio::time::sleep(TIMING.balance).await;
            rig.passes(1).await;
            assert_eq!(rig.trade().issue, Some(TradeIssue::OrderUnresolved));
        }
    }
}

#[tokio::test]
async fn a_request_that_is_read_does_not_void_the_code() {
    let rig = Rig::stuck().await;
    let code = rig.release(&release_request(None)).await.code;
    tokio::time::sleep(TIMING.release_gap).await;
    let confirm = release_request(code);
    let busy = release::Asked {
        running: true,
        ..rig.asked()
    };
    assert!(!busy.release(&confirm).await.unwrap().released);
    assert!(rig.release(&confirm).await.released);
}

#[tokio::test]
async fn a_position_after_a_release_is_seen_without_the_order_history() {
    for status in [503, 429] {
        let rig = Rig::stuck().await;
        assert!(rig.released().await.released);
        // A second one behind it, on another symbol.
        let mut request = release_request(None);
        request.message_id = "9".to_string().try_into().unwrap();
        request.symbol = Some("XYZUSDT".into());
        request.side = Some(jarvis_copier_protocol::PositionSide::Long);
        request.confirm = rig.release(&request).await.code;
        tokio::time::sleep(TIMING.release_gap).await;
        assert!(rig.release(&request).await.released);

        let after = async |fail: &[&'static str], held: &[&str]| {
            {
                let mut fake = rig.fake();
                (fake.fail, fake.fail_status) = (fail.to_vec(), status);
                let held = held.iter().enumerate();
                fake.positions = held
                    .map(|(i, symbol)| (90 + i as u64, "LONG".into(), d("0.01"), (*symbol).into()))
                    .collect();
            }
            tokio::time::sleep(TIMING.balance).await;
            rig.passes(1).await;
            let ledger = rig.desk.ledger();
            let trades = ledger.ledger().trades.iter();
            trades.map(CopiedTrade::has_appeared).collect::<Vec<_>>()
        };
        let history = ["order/history"];
        assert_eq!(after(&history, &["XYZUSDT"]).await, [false, true]);
        assert_eq!(after(&history, &["BTCUSDT"]).await, [true, true]);
        // Nothing can be decided, so what is known stays.
        assert_eq!(after(&history, &[]).await, [true, true]);
        assert_eq!(after(&[], &[]).await, [false, false]);
    }
}

#[tokio::test]
async fn a_trade_that_appeared_stays_listed_and_in_the_ledger() {
    let rig = Rig::new(|_| {}).await;
    let mut ledger = rig.desk.ledger();
    let closed = |id: u64, issue| {
        let mut trade = trade_of();
        trade.message_id = id.to_string().try_into().unwrap();
        trade.phase = TradePhase::Closed;
        (trade.closed_at_ms, trade.issue) = (Some(clock_ms()), issue);
        trade
    };
    ledger
        .update(|l| {
            l.trades
                .push(closed(1, Some(TradeIssue::AppearedAfterRelease)));
            l.trades.extend((2..20).map(|id| closed(id, None)));
        })
        .unwrap();
    let listed = ledger.ledger().status();
    assert_eq!(listed.len(), 11);
    assert_eq!(listed[0].message_id.as_str(), "1");

    let later = clock_ms() + 9 * 86_400_000;
    ledger.archive(later);
    let left = |ledger: &LedgerStore| -> Vec<String> {
        let trades = ledger.ledger().trades.iter();
        trades.map(CopiedTrade::key).collect()
    };
    assert_eq!(left(&ledger), ["alpha:1"]);
    ledger
        .update(|l| l.trades[0].issue = Some(TradeIssue::OrderUnresolved))
        .unwrap();
    ledger.archive(later);
    assert!(left(&ledger).is_empty());
}

#[tokio::test]
async fn only_root_ends_a_trade_over_the_socket() {
    let served = Served::new(TIMING.tick).await;
    let request = BrokerRequest::Release {
        request: Box::new(release_request(None)),
    };
    let line = serde_json::to_string(&request).unwrap() + "\n";
    assert_eq!(
        served.ask(CORE, &line).await,
        json!({"error": {"code": "peer_not_allowed"}})
    );
    let reply = served.ask(ROOT, &line).await;
    let refusals = reply["ok"]["refusals"].as_array().unwrap();
    assert!(refusals.contains(&json!("not_halted")), "{reply}");
    assert!(refusals.contains(&json!("position_open")), "{reply}");
}
