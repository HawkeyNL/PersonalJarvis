//! A fake WEEX on loopback that behaves as documented, unless a test says
//! otherwise. Core's end-to-end test (`jarvis-api/tests/copier/worker/e2e.rs`)
//! includes this file as well, so the module around it has to provide what is
//! imported from `super`.

use std::{
    collections::VecDeque,
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use rust_decimal::Decimal;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{clock_ms, HaltSwitch};

pub(super) fn d(text: &str) -> Decimal {
    Decimal::from_str(text).unwrap()
}

/// What the fake does with the next order.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Place {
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
pub(super) struct Fake {
    pub(super) clock_offset_ms: i64,
    pub(super) price: Decimal,
    /// `[id, side, size, symbol]`
    pub(super) positions: Vec<(u64, String, Decimal, String)>,
    pub(super) orders: Vec<Value>,
    pub(super) algos: Vec<Value>,
    pub(super) leverage: u32,
    pub(super) margin: String,
    pub(super) separated: String,
    /// A filled entry gets its own stop order.
    pub(super) bracket: bool,
    pub(super) reject_stops: bool,
    pub(super) ignore_close: bool,
    pub(super) place: VecDeque<Place>,
    /// Part of an IOC order that fills.
    pub(super) fill: Decimal,
    /// Raised as soon as an entry order arrives.
    pub(super) halt_on_entry: Option<Arc<HaltSwitch>>,
    /// Reads that answer with `fail_status`, which is 503.
    pub(super) fail: Vec<&'static str>,
    pub(super) fail_status: u16,
    /// The stop of an entry is listed before the entry fills.
    pub(super) early_stops: bool,
    /// The open orders are behind and show none; the history lists them with
    /// this status.
    pub(super) open_in_history: Option<&'static str>,
    /// Status that a read by order id gives an open order.
    pub(super) status_by_id: Option<&'static str>,
    /// The position list is behind and shows none.
    pub(super) hide_positions: bool,
    /// Stops at another trigger than the signal's are not listed yet.
    pub(super) hide_moved_stops: bool,
    /// The stop triggers just before the conditional orders are next read,
    /// and WEEX then refuses another one.
    pub(super) stop_out: bool,
    /// With `stop_out`: only half the position is sold, and WEEX refuses one
    /// stop.
    pub(super) half_out: bool,
    /// The conditional orders cannot be read once a stop was sent.
    pub(super) blind_after_stop: bool,
    /// Balance rows instead of 10000 USDT, and how often they were read.
    pub(super) balance: Option<Value>,
    pub(super) balance_reads: u32,
    /// Answer with the position tiers; by default as in the documentation.
    pub(super) risk_limits: Value,
    /// Contracts instead of the usual ones.
    pub(super) contracts: Option<Value>,
    /// Endpoint that answers after 1.5 s.
    pub(super) slow: Option<&'static str>,
    /// Requests that are or were held up by `slow`.
    pub(super) slowed: u32,
    /// Next stop-loss orders answered with a rate limit.
    pub(super) rate_limits: u32,
    /// Next entry cancels answered with a rate limit.
    pub(super) cancel_limits: u32,
    /// Entry cancels answered with a server error.
    pub(super) broken_cancels: bool,
    /// Stop-loss orders cancelled while their side had a position.
    pub(super) stops_lost: u32,
    /// A stop was cancelled while the others did not cover the position.
    pub(super) unprotected: bool,
    /// State-changing calls, in order.
    pub(super) log: Vec<String>,
    /// Bodies of the conditional orders sent.
    pub(super) conditionals: Vec<Value>,
    pub(super) next_id: u64,
}

pub(super) const REJECTED: &str = r#"{"code":-2010,"msg":"refused"}"#;

impl Fake {
    /// An exchange that behaves as documented, with BTCUSDT at 50000.
    pub(super) fn usual() -> Self {
        Self {
            price: d("50000"),
            margin: "CROSSED".into(),
            separated: "COMBINED".into(),
            fail_status: 503,
            risk_limits: json!([{"symbol": "BTCUSDT", "brackets": [
                {"bracket": 1, "notionalFloor": "0", "notionalCap": "2000000",
                 "initialLeverage": 400, "maintMarginRatio": "0.0015"},
                {"bracket": 2, "notionalFloor": "2000000", "notionalCap": "3500000",
                 "initialLeverage": 300, "maintMarginRatio": "0.002"},
            ]}]),
            leverage: 20,
            bracket: true,
            fill: Decimal::ONE,
            ..Self::default()
        }
    }

    pub(super) fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub(super) fn position(&mut self, symbol: &str, side: &str, size: Decimal) -> u64 {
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
    pub(super) fn fill_order(&mut self, i: usize, quantity: Decimal) {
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

    pub(super) fn algo(
        &mut self,
        symbol: &str,
        side: &str,
        client: &str,
        trigger: &Value,
        qty: Decimal,
    ) {
        let id = self.id();
        let above = d(trigger.as_str().unwrap()) > self.price;
        let stop = above == (side == "SHORT");
        self.algos.push(json!({
            "algoId": id, "clientAlgoId": client, "symbol": symbol, "positionSide": side,
            "side": if side == "LONG" { "SELL" } else { "BUY" }, "algoStatus": "UNTRIGGERED",
            "orderType": if stop { "STOP_MARKET" } else { "TAKE_PROFIT_MARKET" },
            "triggerPrice": trigger, "quantity": qty.to_string(),
        }));
    }

    /// The position closes at `price`, as by a triggered stop or a close.
    pub(super) fn exit(&mut self, position_id: u64, price: Decimal) {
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
    pub(super) fn hit_take_profit(&mut self) {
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
    pub(super) fn reduce(&mut self, quantity: Decimal, client: &str) -> u64 {
        let id = self.id();
        let side = self.positions[0].1.clone();
        let part = quantity.min(self.positions[0].2);
        self.positions[0].2 -= part;
        self.positions.retain(|p| !p.2.is_zero());
        self.orders.push(json!({
            "orderId": id, "clientOrderId": client, "symbol": "BTCUSDT", "positionSide": side,
            "side": if side == "LONG" { "SELL" } else { "BUY" },
            "status": "FILLED", "origQty": quantity.to_string(),
            "executedQty": part.to_string(), "avgPrice": self.price.to_string(),
            "reduceOnly": true, "time": clock_ms(),
        }));
        id
    }

    /// Triggers and quantities of the stops below the price.
    pub(super) fn stops(&self) -> Vec<(Decimal, Decimal)> {
        self.algos
            .iter()
            .map(|o| (&o["triggerPrice"], &o["quantity"]))
            .map(|(t, q)| (d(t.as_str().unwrap()), d(q.as_str().unwrap())))
            .filter(|(trigger, _)| *trigger < self.price)
            .collect()
    }

    pub(super) fn is_open(order: &Value) -> bool {
        order["status"] == "NEW"
    }

    pub(super) fn place(&mut self, body: &Value) -> (u16, String) {
        if let Some(switch) = &self.halt_on_entry {
            switch.raise(false);
        }
        let mode = self.place.pop_front().unwrap_or(Place::Normal);
        match mode {
            Place::Reject => return (400, REJECTED.into()),
            Place::LoseOrder => return (500, String::new()),
            _ => {}
        }
        if body["type"] == "MARKET" {
            assert_eq!(body["reduceOnly"], true);
            let side = self.positions[0].1.as_str();
            let closing = if side == "LONG" { "SELL" } else { "BUY" };
            assert_eq!(
                (&body["side"], &body["positionSide"]),
                (&json!(closing), &json!(side))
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
        if self.early_stops {
            let quantity = d(body["quantity"].as_str().unwrap());
            let stop = body["slTriggerPrice"].clone();
            self.algo("BTCUSDT", "LONG", "weex-made", &stop, quantity);
        }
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

    pub(super) fn handle(
        &mut self,
        method: &str,
        path: &str,
        query: &str,
        body: &Value,
    ) -> (u16, String) {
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
        self.balance_reads += u32::from(endpoint == "account/balance");
        if method == "GET" && self.fail.contains(&endpoint) {
            return (self.fail_status, String::new());
        }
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
            ("GET", "market/exchangeInfo") if self.contracts.is_some() => {
                (200, json!({"symbols": self.contracts}).to_string())
            }
            ("GET", "market/riskLimits") => (200, self.risk_limits.to_string()),
            ("GET", "market/exchangeInfo") => (
                200,
                json!({"symbols": [{
                    "symbol": "BTCUSDT", "marginAsset": "USDT", "contractType": "PERPETUAL",
                    "pricePrecision": 1, "quantityPrecision": 4, "maxLeverage": 100,
                    "takerFeeRate": "0.0006", "minOrderSize": "0.0001", "maxOrderSize": "100",
                }, {
                    "symbol": "XYZUSDT", "marginAsset": "USDT", "contractType": "OTHER",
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
            ("GET", "account/balance") if self.balance.is_some() => {
                (200, json!(self.balance).to_string())
            }
            ("GET", "account/balance") => (
                200,
                json!([{"asset": "USDT", "balance": "10000", "availableBalance": "10000"}])
                    .to_string(),
            ),
            ("GET", "account/position/allPosition") => {
                let list: Vec<Value> = self
                    .positions
                    .iter()
                    .filter(|_| !self.hide_positions)
                    .map(|p| json!({"id": p.0, "side": p.1, "size": p.2, "symbol": p.3}))
                    .collect();
                (200, json!(list).to_string())
            }
            ("GET", "account/symbolConfig") => (200, config.to_string()),
            ("GET", "openOrders") if self.open_in_history.is_some() => (200, "[]".into()),
            ("GET", "openOrders") => of_symbol(&self.orders, true),
            ("GET", "order/history") => {
                let closed: Vec<Value> = self
                    .orders
                    .iter()
                    .filter(|o| !Self::is_open(o) || self.open_in_history.is_some())
                    .cloned()
                    .map(|mut o| {
                        if Self::is_open(&o) {
                            o["status"] = json!(self.open_in_history);
                        }
                        o
                    })
                    .collect();
                of_symbol(&closed, false)
            }
            ("GET", "openAlgoOrders") => {
                if std::mem::take(&mut self.stop_out) {
                    self.algos.retain(|o| o["orderType"] != "STOP_MARKET");
                    if self.half_out {
                        self.reduce(self.positions[0].2 / d("2"), "");
                    } else {
                        self.exit(self.positions[0].0, d("49000"));
                    }
                    self.reject_stops = true;
                }
                let shown = |o: &&Value| {
                    !self.hide_moved_stops
                        || o["orderType"] != "STOP_MARKET"
                        || o["triggerPrice"] == "49000"
                };
                let shown: Vec<Value> = self.algos.iter().filter(shown).cloned().collect();
                of_symbol(&shown, false)
            }
            ("GET", "order") => match self
                .orders
                .iter()
                .find(|o| o["orderId"].as_u64() == order_id)
            {
                Some(order) => {
                    let mut order = order.clone();
                    if let Some(status) = self.status_by_id.filter(|_| Self::is_open(&order)) {
                        order["status"] = json!(status);
                    }
                    (200, order.to_string())
                }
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
                    self.reject_stops = !self.half_out;
                    return (400, REJECTED.into());
                }
                if self.rate_limits > 0 && body["planType"] == "STOP_LOSS" {
                    self.rate_limits -= 1;
                    return (429, String::new());
                }
                if self.blind_after_stop && body["planType"] == "STOP_LOSS" {
                    self.fail.push("openAlgoOrders");
                }
                self.conditionals.push(body.clone());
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
            ("DELETE", "order") if self.cancel_limits > 0 => {
                self.cancel_limits -= 1;
                (429, String::new())
            }
            ("DELETE", "order") if self.broken_cancels => (503, String::new()),
            ("DELETE", "order") => {
                let by_client = param("origClientOrderId");
                // Several orders have no client id, so an empty one names none.
                let found = self.orders.iter_mut().find(|o| {
                    o["orderId"].as_u64() == order_id
                        || (!by_client.is_empty() && o["clientOrderId"] == by_client)
                });
                match found {
                    Some(order) if Self::is_open(order) => {
                        order["status"] = json!("CANCELED");
                        ok(1)
                    }
                    _ => (400, r#"{"code":-1054,"msg":"?"}"#.into()),
                }
            }
            ("DELETE", "algoOrder") => {
                let algo = self
                    .algos
                    .iter()
                    .position(|o| o["algoId"].as_u64() == order_id);
                let algo = self.algos.remove(algo.unwrap());
                let covered: Decimal = self.stops().iter().map(|(_, quantity)| quantity).sum();
                self.unprotected |= self.positions.iter().any(|p| p.2 > covered);
                if algo["orderType"] == "STOP_MARKET"
                    && self
                        .positions
                        .iter()
                        .any(|p| json!(p.1) == algo["positionSide"] && json!(p.3) == algo["symbol"])
                {
                    self.stops_lost += 1;
                }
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

pub(super) async fn serve(fake: Arc<Mutex<Fake>>) -> u16 {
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
                let slow = {
                    let mut fake = fake.lock().unwrap();
                    let slow = fake.slow.is_some_and(|name| path.ends_with(name));
                    fake.slowed += u32::from(slow);
                    slow
                };
                if slow {
                    tokio::time::sleep(Duration::from_millis(1_500)).await;
                }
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
