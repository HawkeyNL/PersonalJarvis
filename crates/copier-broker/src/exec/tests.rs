//! Order execution against a fake WEEX on loopback, through the real client.

use std::{collections::VecDeque, fs, os::unix::fs::PermissionsExt, str::FromStr};

use jarvis_signal_template::{EntryPrice, Intent, Side as SignalSide};
use jarvis_weex::Credentials;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::{
    ledger::ledger_file,
    signed::tests::{device, mandate_grant, sign, NO_STATE},
    signed::ResumeGrant,
};

fn d(text: &str) -> Decimal {
    Decimal::from_str(text).unwrap()
}

// ---- fake WEEX ----

/// What the fake does with the next order.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Normal,
    /// Executes it and answers 500.
    LoseReply,
    /// The same, and the order is later listed without its client id.
    LoseReplyAndName,
    /// Answers 500 without executing it.
    LoseOrder,
    Reject,
}

#[derive(Default)]
struct Fake {
    clock_offset_ms: i64,
    price: Decimal,
    /// `[id, side, size, symbol]`
    positions: Vec<(u64, String, Decimal, String)>,
    orders: Vec<Value>,
    algos: Vec<Value>,
    leverage: u32,
    margin: String,
    separated: String,
    /// A filled entry gets its own stop order.
    bracket: bool,
    reject_stops: bool,
    ignore_close: bool,
    place: VecDeque<Place>,
    /// Part of an IOC order that fills.
    fill: Decimal,
    /// Raised as soon as an entry order arrives.
    halt_on_entry: Option<Arc<AtomicBool>>,
    unreadable_orders: bool,
    /// A stop was cancelled while the others did not cover the position.
    unprotected: bool,
    /// State-changing calls, in order.
    log: Vec<String>,
    next_id: u64,
}

const REJECTED: &str = r#"{"code":-2010,"msg":"refused"}"#;

impl Fake {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn position(&mut self, symbol: &str, side: &str, size: Decimal) -> u64 {
        if let Some(p) = self
            .positions
            .iter_mut()
            .find(|p| p.1 == side && p.3 == symbol)
        {
            p.2 += size;
            return p.0;
        }
        let id = self.id();
        self.positions
            .push((id, side.into(), size, symbol.to_owned()));
        id
    }

    /// Fill `quantity` of entry order `i`.
    fn fill_order(&mut self, i: usize, quantity: Decimal) {
        let order = self.orders[i].clone();
        let executed = d(order["executedQty"].as_str().unwrap()) + quantity;
        self.orders[i]["executedQty"] = json!(executed.to_string());
        self.orders[i]["avgPrice"] = json!(self.price.to_string());
        if executed == d(order["origQty"].as_str().unwrap()) {
            self.orders[i]["status"] = json!("FILLED");
        }
        let (symbol, side) = (
            order["symbol"].as_str().unwrap().to_owned(),
            order["positionSide"].as_str().unwrap().to_owned(),
        );
        self.position(&symbol, &side, quantity);
        if self.bracket {
            let stop = order["sl"].clone();
            self.algo(&symbol, &side, "weex-made", &stop, quantity);
        }
    }

    fn algo(&mut self, symbol: &str, side: &str, client: &str, trigger: &Value, qty: Decimal) {
        let id = self.id();
        self.algos.push(json!({
            "algoId": id, "clientAlgoId": client, "symbol": symbol, "positionSide": side,
            "side": if side == "LONG" { "SELL" } else { "BUY" }, "algoStatus": "UNTRIGGERED",
            "triggerPrice": trigger, "quantity": qty.to_string(),
        }));
    }

    /// The position closes at `price`, as by a triggered stop or a close.
    fn exit(&mut self, position_id: u64, price: Decimal) {
        let i = self
            .positions
            .iter()
            .position(|p| p.0 == position_id)
            .unwrap();
        let (_, side, size, symbol) = self.positions.remove(i);
        let id = self.id();
        self.orders.push(json!({
            "orderId": id, "clientOrderId": "", "symbol": symbol, "positionSide": side,
            "side": if side == "LONG" { "SELL" } else { "BUY" }, "status": "FILLED",
            "origQty": size.to_string(), "executedQty": size.to_string(),
            "avgPrice": price.to_string(), "reduceOnly": true, "time": clock_ms(),
        }));
    }

    /// The take-profit nearest to the entry triggers.
    fn hit_take_profit(&mut self) {
        let of = |o: &Value| d(o["triggerPrice"].as_str().unwrap());
        let targets = self.algos.iter().enumerate();
        let (i, price) = targets
            .map(|(i, o)| (i, of(o)))
            .filter(|(_, trigger)| *trigger > self.price)
            .min_by_key(|(_, trigger)| *trigger)
            .unwrap();
        let order = self.algos.remove(i);
        self.price = price;
        self.reduce(d(order["quantity"].as_str().unwrap()), "");
    }

    /// `quantity` of the only position is sold.
    fn reduce(&mut self, quantity: Decimal, client: &str) -> u64 {
        let id = self.id();
        let part = quantity.min(self.positions[0].2);
        self.positions[0].2 -= part;
        self.positions.retain(|p| !p.2.is_zero());
        self.orders.push(json!({
            "orderId": id, "clientOrderId": client, "symbol": "BTCUSDT", "positionSide": "LONG",
            "side": "SELL", "status": "FILLED", "origQty": quantity.to_string(),
            "executedQty": part.to_string(), "avgPrice": self.price.to_string(),
            "reduceOnly": true, "time": clock_ms(),
        }));
        id
    }

    /// Triggers and quantities of the stops below the price.
    fn stops(&self) -> Vec<(Decimal, Decimal)> {
        self.algos
            .iter()
            .map(|o| (&o["triggerPrice"], &o["quantity"]))
            .map(|(t, q)| (d(t.as_str().unwrap()), d(q.as_str().unwrap())))
            .filter(|(trigger, _)| *trigger < self.price)
            .collect()
    }

    fn is_open(order: &Value) -> bool {
        order["status"] == "NEW"
    }

    fn place(&mut self, body: &Value) -> (u16, String) {
        if let Some(flag) = &self.halt_on_entry {
            flag.store(true, Ordering::SeqCst);
        }
        let mode = self.place.pop_front().unwrap_or(Place::Normal);
        match mode {
            Place::Reject => return (400, REJECTED.into()),
            Place::LoseOrder => return (500, String::new()),
            _ => {}
        }
        if body["type"] == "MARKET" {
            assert_eq!(body["reduceOnly"], true);
            assert_eq!(
                (&body["side"], &body["positionSide"]),
                (&json!("SELL"), &json!("LONG"))
            );
            let quantity = d(body["quantity"].as_str().unwrap());
            let id = self.reduce(quantity, body["newClientOrderId"].as_str().unwrap());
            return match mode {
                Place::Normal => (200, format!(r#"{{"success":true,"orderId":"{id}"}}"#)),
                _ => (500, String::new()),
            };
        }
        let id = self.id();
        self.orders.push(json!({
            "orderId": id, "clientOrderId": body["newClientOrderId"], "symbol": body["symbol"],
            "side": body["side"], "positionSide": body["positionSide"], "status": "NEW",
            "price": body["price"], "origQty": body["quantity"], "executedQty": "0",
            "avgPrice": "0", "sl": body["slTriggerPrice"], "time": clock_ms(),
        }));
        if mode == Place::LoseReplyAndName {
            self.orders.last_mut().unwrap()["clientOrderId"] = json!("");
        }
        if body["timeInForce"] == "IOC" {
            let i = self.orders.len() - 1;
            let quantity = (d(body["quantity"].as_str().unwrap()) * self.fill).round_dp(4);
            if quantity > Decimal::ZERO {
                self.fill_order(i, quantity);
            }
            if Self::is_open(&self.orders[i]) {
                self.orders[i]["status"] = json!("CANCELED");
            }
        }
        match mode {
            Place::LoseReply | Place::LoseReplyAndName => (500, String::new()),
            _ => (200, format!(r#"{{"success":true,"orderId":"{id}"}}"#)),
        }
    }

    fn handle(&mut self, method: &str, path: &str, query: &str, body: &Value) -> (u16, String) {
        let param = |name: &str| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
                .unwrap_or_default()
                .to_owned()
        };
        let order_id = param("orderId").parse::<u64>().ok();
        let of_symbol = |list: &[Value], open_only: bool| {
            let found: Vec<&Value> = list
                .iter()
                .filter(|o| o["symbol"] == param("symbol").as_str())
                .filter(|o| !open_only || Self::is_open(o))
                .collect();
            (200, json!(found).to_string())
        };
        let endpoint = path.strip_prefix("/capi/v3/").unwrap();
        if method != "GET" {
            self.log.push(match endpoint {
                "placeTpSlOrder" => body["planType"].as_str().unwrap().to_owned(),
                _ => format!("{method} {endpoint}"),
            });
        }
        let ok = |id: u64| (200, format!(r#"{{"success":true,"orderId":"{id}"}}"#));
        let config = json!({
            "symbol": "BTCUSDT", "marginType": self.margin, "separatedType": self.separated,
            "isolatedLongLeverage": self.leverage, "isolatedShortLeverage": self.leverage,
        });
        match (method, endpoint) {
            ("GET", "market/time") => {
                let now = clock_ms().saturating_add_signed(self.clock_offset_ms);
                (200, json!({ "serverTime": now }).to_string())
            }
            ("GET", "market/exchangeInfo") => (
                200,
                json!({"symbols": [{
                    "symbol": "BTCUSDT", "marginAsset": "USDT", "contractType": "PERPETUAL",
                    "pricePrecision": 1, "quantityPrecision": 4, "maxLeverage": 100,
                    "takerFeeRate": "0.0006", "minOrderSize": "0.0001", "maxOrderSize": "100",
                }]})
                .to_string(),
            ),
            ("GET", "market/ticker/bookTicker") => (
                200,
                json!([{"symbol": "BTCUSDT", "bidPrice": self.price, "bidQty": "1",
                    "askPrice": self.price, "askQty": "1"}])
                .to_string(),
            ),
            ("GET", "account/balance") => (
                200,
                json!([{"asset": "USDT", "balance": "10000", "availableBalance": "10000"}])
                    .to_string(),
            ),
            ("GET", "account/position/allPosition") => {
                let list: Vec<Value> = self
                    .positions
                    .iter()
                    .map(|p| json!({"id": p.0, "side": p.1, "size": p.2, "symbol": p.3}))
                    .collect();
                (200, json!(list).to_string())
            }
            ("GET", "account/symbolConfig") => (200, config.to_string()),
            ("GET", "openOrders") => of_symbol(&self.orders, true),
            ("GET", "order/history") => {
                let closed: Vec<Value> = self
                    .orders
                    .iter()
                    .filter(|o| !Self::is_open(o))
                    .cloned()
                    .collect();
                of_symbol(&closed, false)
            }
            ("GET", "openAlgoOrders") => of_symbol(&self.algos, false),
            ("GET", "order") => match self
                .orders
                .iter()
                .find(|o| o["orderId"].as_u64() == order_id)
            {
                Some(order) if !self.unreadable_orders => (200, order.to_string()),
                _ => (400, REJECTED.into()),
            },
            ("POST", "account/marginType") => {
                self.margin = "ISOLATED".into();
                (200, r#"{"code":"200","msg":"success"}"#.into())
            }
            ("POST", "account/leverage") => {
                let text = body["isolatedLongLeverage"].as_str().unwrap();
                self.leverage = text.parse().unwrap();
                let mut config = config;
                config["isolatedLongLeverage"] = json!(text);
                config["isolatedShortLeverage"] = json!(text);
                (200, config.to_string())
            }
            ("POST", "order") => self.place(body),
            ("POST", "placeTpSlOrder") => {
                if self.reject_stops && body["planType"] == "STOP_LOSS" {
                    return (400, REJECTED.into());
                }
                let quantity = d(body["quantity"].as_str().unwrap());
                let (symbol, side) = (
                    body["symbol"].as_str().unwrap(),
                    body["positionSide"].as_str().unwrap(),
                );
                let client = body["clientAlgoId"].as_str().unwrap();
                self.algo(symbol, side, client, &body["triggerPrice"], quantity);
                (
                    200,
                    json!([{"success": true, "orderId": self.next_id}]).to_string(),
                )
            }
            ("DELETE", "order") => {
                let by_client = param("origClientOrderId");
                let found = self
                    .orders
                    .iter_mut()
                    .find(|o| o["orderId"].as_u64() == order_id || o["clientOrderId"] == by_client);
                match found {
                    Some(order) if Self::is_open(order) => {
                        order["status"] = json!("CANCELED");
                        ok(1)
                    }
                    _ => (400, r#"{"code":-1054,"msg":"?"}"#.into()),
                }
            }
            ("DELETE", "algoOrder") => {
                self.algos.retain(|o| o["algoId"].as_u64() != order_id);
                let covered: Decimal = self.stops().iter().map(|(_, quantity)| quantity).sum();
                self.unprotected |= self.positions.iter().any(|p| p.2 > covered);
                ok(1)
            }
            ("POST", "closePositions") => {
                assert!(body["symbol"].is_string(), "close without a symbol");
                let id = body["positionId"].as_u64().unwrap();
                if self.ignore_close {
                    return (500, String::new());
                }
                self.exit(id, self.price);
                (
                    200,
                    json!([{"success": true, "positionId": id}]).to_string(),
                )
            }
            _ => panic!("unexpected call {method} {path}"),
        }
    }
}

async fn serve(fake: Arc<Mutex<Fake>>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let fake = fake.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                let (head, body) = loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(|v| v.parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break (head.to_owned(), body.to_owned());
                    }
                };
                let mut words = head.split_whitespace();
                let (method, target) = (words.next().unwrap(), words.next().unwrap());
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                let body = serde_json::from_str(&body).unwrap_or(Value::Null);
                let (status, reply) = fake.lock().unwrap().handle(method, path, query, &body);
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{reply}",
                            reply.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    port
}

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
        let fake = Arc::new(Mutex::new(Fake {
            price: d("50000"),
            margin: "CROSSED".into(),
            separated: "COMBINED".into(),
            leverage: 20,
            bracket: true,
            fill: Decimal::ONE,
            ..Fake::default()
        }));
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
    rig.fake().unreadable_orders = true;
    // Neither the id lookup nor the open orders show it.
    rig.fake().fill_order(0, d("0.01"));
    rig.fake().orders[0]["clientOrderId"] = json!("lost");
    assert!(!rig.trader().pass().await);
    assert_eq!(rig.trade().protected_qty, d("0.01"));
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
    rig.desk.halted.store(false, Ordering::SeqCst);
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
        .for_each(|tp| tp.refused = true);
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
async fn a_followup_before_the_fill_can_only_cancel() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&range("1")).await;
    let sl = Action::UpdateSl(d("49500"));
    let half = Action::ClosePartial(d("50"));
    let request = followup("2", Link::Reply, &[sl, half]);
    assert_eq!(
        rig.applied(&request).await,
        [(sl, SkipReason::NoPosition), (half, SkipReason::NoPosition)]
    );
    assert_eq!(rig.count("DELETE order"), 0);
    assert_eq!(rig.applied(&reply("3", Action::Cancel)).await, []);
    let trade = rig.until_closed().await;
    assert_eq!((trade.realized_pnl, trade.issue), (Some(d("0")), None));
    assert_eq!(rig.count("DELETE order"), 2);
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
async fn too_many_followups_leave_only_close_all() {
    let rig = Rig::new(|_| {}).await;
    rig.accepted(&market("1")).await;
    let mut trade = rig.trade();
    trade.followups = (0..MAX_FOLLOWUPS)
        .map(|i| format!("f{i}").try_into().unwrap())
        .collect();
    assert!(rig.trader().save(&trade));
    let half = Action::ClosePartial(d("50"));
    assert_eq!(
        rig.applied(&reply("2", half)).await,
        [(half, SkipReason::TooManyFollowups)]
    );
    assert_eq!(rig.applied(&reply("3", Action::CloseAll)).await, []);
    rig.until_closed().await;
    assert_eq!(rig.count("POST order"), 1);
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
    assert!(!rig.desk.halted.load(Ordering::SeqCst));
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
    assert!(desk.halted.load(Ordering::SeqCst) && desk.ledger().was_reset());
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
    assert!(rig.desk.halted.load(Ordering::SeqCst));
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
    ledger.archive(clock_ms() + 7 * 86_400_000);
    assert_eq!(ledger.ledger().trades.len(), 1);
    ledger.archive(clock_ms() + 9 * 86_400_000);
    assert!(ledger.ledger().trades.is_empty());
    let archive = rig.dir.path().join("archive-simulation.jsonl");
    let lines = fs::read_to_string(archive).unwrap();
    assert_eq!(lines.lines().count(), 1);
    let trade: CopiedTrade = serde_json::from_str(lines.trim()).unwrap();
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
