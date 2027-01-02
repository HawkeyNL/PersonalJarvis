//! The copied trades of one environment, in `ledger-<environment>.json`.
//!
//! Written with the same atomic 0600 writes as the state. An order is
//! recorded before it is sent, so after a crash the broker knows every order
//! that may exist. A missing or corrupt ledger starts empty with that
//! environment halted.
//!
//! For the owner:
//! - Flatten before going back to an older broker. When the ledger has
//!   something it would misunderstand, it leaves the file alone and starts
//!   halted, so it does not watch the trades that are open.
//! - After restoring a ledger from a backup, remove `complete_since_ms` from
//!   the file before the start, and compare WEEX with Status by hand. The
//!   backup lacks what happened after it, and its `complete_since_ms` would
//!   claim otherwise.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use jarvis_copier_risk::{EntryMode, Environment, RiskState, Strategy, Trade, TrimSome};
use jarvis_weex::{AlgoOrder, ClientOrderId, Order, OrderStatus, PositionSide, Side, Symbol};
use rust_decimal::Decimal;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    exec::clock_ms,
    position_side,
    state::{env_name, load, set_aside, write_atomic, MAX_STATE_BYTES},
    AccountBalance, AccountStatus, AutoDisable, BrokerError, MessageId, ReleaseOrder, ReleaseProof,
    ReleaseRequest, StrategyId, TradeIssue, TradePhase, TradeStatus,
};

const SCHEMA_VERSION: u32 = 1;
/// See [`Ledger::requires`]: such a trade may have no orders and no budget.
pub(crate) const ENDED_BY_OWNER: &str = "ended_by_owner";
const DAY_MS: u64 = 86_400_000;
const WEEK_MS: u64 = 7 * DAY_MS;
/// Closed trades stay in the ledger for the weekly limit and the longest
/// cooldown, then move to the archive.
const KEEP_CLOSED_MS: u64 = 8 * DAY_MS;
/// Most trades in the ledger; Open is refused when it is full.
pub(crate) const MAX_TRADES: usize = 300;
/// The archive is rotated once at this size: at most two files are kept.
const MAX_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024;
/// Closed trades listed in Status.
const STATUS_CLOSED: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// Raised only when an older broker cannot even read `requires`.
    schema_version: u32,
    /// Names of what this ledger has that an older broker would misunderstand:
    /// one that does not know a name leaves the file alone. An unknown field
    /// without a name is left out by an older broker. So a new field that is
    /// not merely information needs a name in [`Self::required`], and so does
    /// a new setting in `Strategy` or any other new form of an existing field.
    #[serde(default)]
    requires: Vec<String>,
    /// Every trade of a signal sent after this is in `trades`. Moves forward
    /// when a trade goes to the archive. A ledger from before this field
    /// cannot tell whether it was ever reset, so it starts now.
    #[serde(default = "clock_ms")]
    complete_since_ms: u64,
    /// Oldest first.
    pub trades: Vec<CopiedTrade>,
    /// Why the broker disabled a strategy, until a new mandate is signed.
    pub disabled: BTreeMap<StrategyId, AutoDisable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopiedTrade {
    pub strategy_id: StrategyId,
    pub message_id: MessageId,
    pub posted_at_ms: u64,
    pub edited_at_ms: Option<u64>,
    pub opened_at_ms: u64,
    pub symbol: String,
    pub side: PositionSide,
    /// Exit settings from the mandate the trade was opened under.
    pub strategy: Strategy,
    /// Trigger of the stop-loss that protects the position now.
    pub stop_loss: Decimal,
    /// Where it should move to. It replaces `stop_loss` once orders at the
    /// new trigger cover the position; only then are the old ones cancelled.
    #[serde(default)]
    pub new_stop: Option<Decimal>,
    /// Other triggers used before: orders at these are leftovers to cancel.
    #[serde(default)]
    pub old_stops: Vec<Decimal>,
    #[serde(default)]
    pub tp1: Tp1,
    /// Automatic moves of the stop to the entry so far.
    #[serde(default)]
    pub tp1_moves: u32,
    /// A stop was sent and never listed. It may still appear, also after the
    /// trade was closed.
    #[serde(default)]
    pub late_stop: bool,
    /// The position and every entry order were read since the broker
    /// started. Not written, so it is false again after a restart.
    #[serde(skip)]
    pub read_since_start: bool,
    /// See [`TradeStatus::read_at_ms`]. Not written either.
    #[serde(skip)]
    pub read_at_ms: Option<u64>,
    /// See [`TradeStatus::stop_confirmed_at_ms`]. Not written either.
    #[serde(skip)]
    pub stop_confirmed_at_ms: Option<u64>,
    /// Take-profit levels of the signal.
    pub tps: Vec<Decimal>,
    /// Worst-case loss budgeted at entry. Counted as open risk until closed.
    pub risk: Decimal,
    /// Taker fee per side, as a fraction.
    pub taker_fee: Decimal,
    pub phase: TradePhase,
    pub legs: Vec<Leg>,
    #[serde(default)]
    pub leverage: Option<u32>,
    #[serde(default)]
    pub weex_maintenance_margin_pct: Option<Decimal>,
    /// Resting entries are no longer wanted.
    #[serde(default)]
    pub cancel_entries: bool,
    /// Orders of partial closes, each sent at most once.
    #[serde(default)]
    pub exits: Vec<Leg>,
    /// Follow-up messages already handled for this trade.
    #[serde(default)]
    pub followups: Vec<MessageId>,
    /// Filled quantity that went with an earlier position of this trade.
    #[serde(default)]
    pub gone_qty: Decimal,
    pub position_id: Option<u64>,
    /// Quantity of the position that is still open.
    pub remaining: Decimal,
    /// Most of the position that can be the copier's: raised by its fills,
    /// lowered when the position shrinks. What exceeds it was bought by
    /// someone else.
    pub own_qty: Decimal,
    /// Since when a fill is waiting to show up in the position.
    pub fill_since_ms: Option<u64>,
    /// Own quantity last seen under `position_id`.
    pub held_qty: Decimal,
    /// When a filled position was first not listed.
    pub absent_since_ms: Option<u64>,
    /// Since when the position is larger than the copier's own fills.
    pub excess_since_ms: Option<u64>,
    /// It stayed larger: it holds foreign quantity, for good.
    pub foreign: bool,
    /// Quantity covered by stop-loss orders seen on the exchange.
    pub protected_qty: Decimal,
    pub stop_attempts: u32,
    pub close_attempts: u32,
    /// Filled quantity the take-profits below were planned for.
    pub tp_planned_qty: Decimal,
    pub take_profits: Vec<TakeProfit>,
    pub closed_at_ms: Option<u64>,
    pub realized_pnl: Option<Decimal>,
    pub issue: Option<TradeIssue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_by_owner: Option<ReleaseProof>,
}

/// TP1 as seen on the exchange, for a strategy that then moves the stop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tp1 {
    #[default]
    Waiting,
    /// Reached; the stop still has to move.
    Hit,
    /// The stop is at the entry or better, or moving it was given up.
    Handled,
}

/// One entry order or partial close.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leg {
    pub client_order_id: String,
    pub price: Decimal,
    pub quantity: Decimal,
    pub immediate: bool,
    pub state: LegState,
    pub sent_at_ms: u64,
    /// When WEEX created it, on its clock; 0 when not reported.
    pub created_ms: u64,
    /// Since when it is final with the quantity it reports now.
    pub final_since_ms: Option<u64>,
    /// Since when it could not be read or found.
    pub unread_since_ms: Option<u64>,
    /// When WEEX first answered a cancel of it; `None` while it may rest.
    pub cancel_answered_ms: Option<u64>,
    pub order_id: Option<u64>,
    pub filled: Decimal,
    pub avg_price: Option<Decimal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegState {
    /// Not sent yet.
    Planned,
    /// Recorded as sent, no answer yet: it may or may not exist.
    Sent,
    /// WEEX has it and it may still fill.
    Live,
    /// Filled or cancelled: final.
    Done,
    /// WEEX does not have it: refused, never sent or never found.
    NotPlaced,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeProfit {
    pub client_algo_id: String,
    pub trigger_price: Decimal,
    pub quantity: Decimal,
    pub sent: bool,
    /// WEEX acknowledged or listed it.
    pub confirmed: bool,
}

/// Names one signal in one environment's ledger; order ids derive from it.
/// Unambiguous: a strategy id has no `:`.
pub fn signal_key(strategy_id: &StrategyId, message_id: &MessageId) -> String {
    format!("{}:{}", strategy_id.as_str(), message_id.as_str())
}

impl CopiedTrade {
    pub fn key(&self) -> String {
        signal_key(&self.strategy_id, &self.message_id)
    }

    /// It is closed here, and WEEX has an order or a position of it after all.
    pub fn has_appeared(&self) -> bool {
        self.issue == Some(TradeIssue::AppearedAfterRelease)
    }

    pub fn is_open(&self) -> bool {
        self.phase != TradePhase::Closed
    }

    pub fn filled(&self) -> Decimal {
        self.legs.iter().map(|leg| leg.filled).sum()
    }

    /// Take over fills reported since `before`, the filled quantity then.
    pub fn add_fills(&mut self, before: Decimal, now_ms: u64) {
        let new = self.filled() - before;
        if new > Decimal::ZERO {
            self.own_qty += new;
            self.fill_since_ms = Some(now_ms);
        }
    }

    /// Quantity that entry orders in `state` may still have filled.
    pub fn pending(&self, state: LegState) -> Decimal {
        self.legs
            .iter()
            .filter(|leg| leg.state == state)
            .map(|leg| (leg.quantity - leg.filled).max(Decimal::ZERO))
            .sum()
    }

    /// An entry order should finish any moment: unlike a resting limit.
    pub fn in_motion(&self) -> bool {
        self.legs.iter().any(|leg| {
            leg.state == LegState::Sent || (leg.immediate && leg.state == LegState::Live)
        })
    }

    /// The position may hold quantity that is not the copier's: keep the
    /// stop-loss, never close it.
    pub fn is_mixed(&self) -> bool {
        self.foreign || self.excess_since_ms.is_some()
    }

    /// An entry order can still fill.
    pub fn has_pending(&self) -> bool {
        self.legs
            .iter()
            .any(|leg| matches!(leg.state, LegState::Sent | LegState::Live))
    }

    /// See [`TradeStatus::entries_resting`]. Planned counts too: an Open is
    /// then still sending.
    fn entries_resting(&self) -> bool {
        let unread = self.is_open() && !self.read_since_start;
        unread
            || self
                .legs
                .iter()
                .any(|leg| !matches!(leg.state, LegState::Done | LegState::NotPlaced))
    }

    /// A partial close has no final outcome yet.
    pub fn exit_pending(&self) -> bool {
        self.exits
            .iter()
            .any(|leg| matches!(leg.state, LegState::Sent | LegState::Live))
    }

    /// Whether the next pass has to read orders: one can still change, or the
    /// position is gone and its exits are looked up.
    pub fn needs_orders(&self) -> bool {
        self.has_pending()
            || self.exit_pending()
            || self.phase == TradePhase::Closing
            || self.absent_since_ms.is_some()
            || !self.read_since_start
    }

    fn closed_partly(&self) -> Decimal {
        self.exits.iter().map(|leg| leg.filled).sum()
    }

    /// What partial closes sold is not ours any more, also while the position
    /// does not show it yet.
    pub fn take_off_exits(&mut self) {
        let most = self.filled() - self.gone_qty - self.closed_partly();
        self.own_qty = self.own_qty.min(most.max(Decimal::ZERO));
    }

    /// The position ended or was replaced: everything but `own_qty` is gone.
    pub fn count_gone(&mut self) {
        self.gone_qty = self.filled() - self.closed_partly() - self.own_qty;
    }

    /// The position is smaller than the entries and partial closes explain,
    /// and a take-profit is no longer listed: it was reached. A take-profit
    /// further out implies TP1 too.
    pub fn take_profit_hit(&self, listed: &[AlgoOrder]) -> bool {
        let reduced: Decimal = self
            .exits
            .iter()
            .map(|leg| match leg.state {
                LegState::Sent | LegState::Live => leg.quantity,
                _ => leg.filled,
            })
            .sum();
        self.filled() - self.gone_qty - reduced > self.remaining
            && self.take_profits.iter().any(|tp| {
                tp.confirmed
                    && !listed
                        .iter()
                        .any(|order| order.client_algo_id == tp.client_algo_id)
            })
    }

    /// The side that closes the position.
    pub fn exit_side(&self) -> Side {
        match self.side {
            PositionSide::Long => Side::Sell,
            PositionSide::Short => Side::Buy,
        }
    }

    /// Average fill price; the limit price, which is the worst fill, where
    /// WEEX reported none.
    pub fn entry(&self) -> Decimal {
        let filled = self.filled();
        if filled <= Decimal::ZERO {
            return self.legs.first().map_or(Decimal::ZERO, |leg| leg.price);
        }
        let fallback = self.legs.first().map_or(Decimal::ZERO, |leg| leg.price);
        self.legs
            .iter()
            .try_fold(Decimal::ZERO, |sum, leg| {
                sum.checked_add(leg.filled.checked_mul(leg.avg_price.unwrap_or(leg.price))?)
            })
            .and_then(|cost| cost.checked_div(filled))
            .unwrap_or(fallback)
    }

    /// Exit quantity found in `orders` (at most what was filled) and the PnL
    /// of that quantity after taker fees on both sides. Funding is not in
    /// it: WEEX reports that elsewhere. Exits from before the first entry
    /// belong to an earlier trade. An order listed twice counts once, with
    /// the largest quantity reported. Numbers that overflow count as not
    /// found.
    pub fn realized(&self, orders: &[Order]) -> (Decimal, Decimal) {
        self.realized_checked(orders).unwrap_or_default()
    }

    fn realized_checked(&self, orders: &[Order]) -> Option<(Decimal, Decimal)> {
        let filled = self.filled();
        let entry = self.entry();
        let opened = self.legs.iter().filter(|leg| leg.filled > Decimal::ZERO);
        let opened = opened.map(|leg| leg.created_ms).min().unwrap_or(0);
        let mut exits: Vec<&Order> = orders
            .iter()
            .filter(|order| {
                order.symbol == self.symbol
                    && order.position_side == self.side
                    && order.side == self.exit_side()
                    && (order.time == 0 || order.time >= opened)
            })
            .collect();
        exits.sort_by_key(|order| (order.order_id, std::cmp::Reverse(order.executed_qty)));
        exits.dedup_by_key(|order| order.order_id);
        exits.sort_by_key(|order| order.time);
        let (mut quantity, mut pnl) = (Decimal::ZERO, Decimal::ZERO);
        for order in exits {
            let (Some(executed), Some(price)) = (order.executed_qty, order.avg_price) else {
                continue;
            };
            let part = executed.min(filled - quantity);
            if part <= Decimal::ZERO || price <= Decimal::ZERO {
                continue;
            }
            let gain = match self.side {
                PositionSide::Long => price.checked_sub(entry)?,
                PositionSide::Short => entry.checked_sub(price)?,
            };
            let fees = self.taker_fee.checked_mul(entry.checked_add(price)?)?;
            quantity += part;
            pnl = pnl.checked_add(part.checked_mul(gain.checked_sub(fees)?)?)?;
        }
        Some((quantity, pnl))
    }

    pub fn status(&self) -> TradeStatus {
        TradeStatus {
            strategy_id: self.strategy_id.clone(),
            message_id: self.message_id.clone(),
            symbol: self.symbol.clone(),
            side: position_side(self.side),
            phase: self.phase,
            reconciling: self
                .legs
                .iter()
                .chain(&self.exits)
                .any(|leg| leg.state == LegState::Sent),
            entries_resting: self.entries_resting(),
            protected: self.remaining > Decimal::ZERO && self.protected_qty >= self.remaining,
            filled: self.filled(),
            remaining: self.remaining,
            entry: self.entry().round_dp(10),
            stop_loss: self.stop_loss,
            moving_stop_to: self.new_stop,
            take_profits: self.tps.clone(),
            leverage: self.leverage,
            weex_maintenance_margin_pct: self.weex_maintenance_margin_pct,
            opened_at_ms: self.opened_at_ms,
            closed_at_ms: self.closed_at_ms,
            realized_pnl: self.realized_pnl.map(|pnl| pnl.round_dp(4)),
            issue: self.issue,
            ended_by_owner: self.ended_by_owner,
            stop_confirmed_at_ms: self.stop_confirmed_at_ms,
            read_at_ms: self.read_at_ms,
        }
    }

    /// The closed record of a trade this ledger never had, so its signal is
    /// not opened later. It has no orders, prices or budget.
    pub fn never_known(
        request: &ReleaseRequest,
        symbol: &str,
        side: jarvis_copier_protocol::PositionSide,
    ) -> Self {
        let now = clock_ms();
        Self {
            strategy_id: request.strategy_id.clone(),
            message_id: request.message_id.clone(),
            posted_at_ms: now,
            edited_at_ms: None,
            opened_at_ms: now,
            symbol: symbol.to_owned(),
            side: match side {
                jarvis_copier_protocol::PositionSide::Long => PositionSide::Long,
                jarvis_copier_protocol::PositionSide::Short => PositionSide::Short,
            },
            strategy: Strategy::default(),
            stop_loss: Decimal::ZERO,
            new_stop: None,
            old_stops: Vec::new(),
            tp1: Tp1::Waiting,
            tp1_moves: 0,
            late_stop: false,
            read_since_start: false,
            read_at_ms: None,
            stop_confirmed_at_ms: None,
            tps: Vec::new(),
            risk: Decimal::ZERO,
            taker_fee: Decimal::ZERO,
            phase: TradePhase::Open,
            legs: Vec::new(),
            leverage: None,
            weex_maintenance_margin_pct: None,
            cancel_entries: false,
            exits: Vec::new(),
            followups: Vec::new(),
            gone_qty: Decimal::ZERO,
            position_id: None,
            remaining: Decimal::ZERO,
            own_qty: Decimal::ZERO,
            fill_since_ms: None,
            held_qty: Decimal::ZERO,
            absent_since_ms: None,
            excess_since_ms: None,
            foreign: false,
            protected_qty: Decimal::ZERO,
            stop_attempts: 0,
            close_attempts: 0,
            tp_planned_qty: Decimal::ZERO,
            take_profits: Vec::new(),
            closed_at_ms: None,
            realized_pnl: None,
            issue: None,
            ended_by_owner: None,
        }
    }

    /// Since when the end of an order is overdue; of the longest one.
    pub fn unresolved_since(&self) -> Option<u64> {
        let legs = self.legs.iter().chain(&self.exits);
        legs.filter_map(Leg::unresolved_since).min()
    }

    pub fn release_orders(&self) -> Vec<ReleaseOrder> {
        let order = |leg: &Leg, reduces| ReleaseOrder {
            order_id: leg.order_id,
            client_order_id: leg.client_order_id.clone(),
            reduces,
            quantity: leg.quantity,
            filled: leg.filled,
            state: match leg.state {
                LegState::Planned => "planned",
                LegState::Sent => "sent",
                LegState::Live => "live",
                LegState::Done => "done",
                LegState::NotPlaced => "not_placed",
            }
            .into(),
            unresolved_since_ms: leg.unresolved_since(),
        };
        let entries = self.legs.iter().map(|leg| order(leg, false));
        entries
            .chain(self.exits.iter().map(|leg| order(leg, true)))
            .collect()
    }

    /// Close it on the owner's word or what WEEX showed him. An order
    /// without an end is written off. `known` is the result of the exits
    /// that were found; a better one than the full loss is not believed.
    pub fn end_by_owner(&mut self, known: Decimal, proof: ReleaseProof) {
        for leg in self.legs.iter_mut().chain(&mut self.exits) {
            if leg.state != LegState::Done {
                leg.state = LegState::NotPlaced;
            }
        }
        self.phase = TradePhase::Closed;
        self.closed_at_ms = Some(clock_ms());
        self.realized_pnl = Some(known.min(-self.risk));
        self.remaining = Decimal::ZERO;
        self.own_qty = Decimal::ZERO;
        self.held_qty = Decimal::ZERO;
        self.new_stop = None;
        self.issue = Some(TradeIssue::OrderUnresolved);
        self.ended_by_owner = Some(proof);
    }

    /// The trade as the risk checks see it. The whole entry budget counts as
    /// open risk until the trade is closed.
    pub fn for_risk(&self) -> Option<Trade> {
        Some(Trade {
            symbol: Symbol::new(&self.symbol).ok()?,
            channel: self.strategy_id.as_str().to_owned(),
            side: self.side,
            entry: self.entry(),
            sl: self.stop_loss,
            quantity: self.remaining,
            open_risk: self.risk,
            position_id: self.position_id,
            pending_entries: self
                .legs
                .iter()
                .filter(|leg| matches!(leg.state, LegState::Sent | LegState::Live))
                .map(|leg| ClientOrderId::new(&leg.client_order_id).ok())
                .collect::<Option<_>>()?,
            sl_order_ids: Vec::new(),
            tp_order_ids: Vec::new(),
        })
    }

    fn is_valid(&self) -> bool {
        Symbol::new(&self.symbol).is_ok()
            // One that the owner ended may have been unknown until then.
            && (self.ended_by_owner.is_some()
                || (!self.legs.is_empty() && self.stop_loss > Decimal::ZERO))
            && self.risk >= Decimal::ZERO
            && self.remaining >= Decimal::ZERO
            && self.is_open() == self.closed_at_ms.is_none()
            && self.is_open() == self.realized_pnl.is_none()
            && self.new_stop.is_none_or(|stop| stop > Decimal::ZERO)
            && self.legs.iter().chain(&self.exits).all(|leg| {
                ClientOrderId::new(&leg.client_order_id).is_ok()
                    && leg.quantity > Decimal::ZERO
                    && leg.price > Decimal::ZERO
                    && leg.filled >= Decimal::ZERO
            })
            && self.take_profits.iter().all(|tp| {
                ClientOrderId::new(&tp.client_algo_id).is_ok()
                    && tp.quantity > Decimal::ZERO
                    && tp.trigger_price > Decimal::ZERO
            })
    }
}

impl Leg {
    fn unresolved_since(&self) -> Option<u64> {
        let waits = matches!(self.state, LegState::Sent | LegState::Live);
        let since = [self.unread_since_ms, self.cancel_answered_ms];
        since.into_iter().flatten().min().filter(|_| waits)
    }

    /// Take over what WEEX reports. False when the report lacks the filled
    /// quantity: the leg then stays as it was. `ended`: the order is only in
    /// the history, so a status we do not know is final. One that still works
    /// by its status is not: the open orders may be behind.
    pub fn update(&mut self, order: &Order, ended: bool, now_ms: u64) -> bool {
        let Some(executed) = order.executed_qty else {
            return false;
        };
        self.order_id = Some(order.order_id);
        let before = self.filled;
        self.filled = self.filled.max(executed.min(self.quantity));
        self.created_ms = order.time;
        self.avg_price = order
            .avg_price
            .filter(|price| *price > Decimal::ZERO)
            .filter(|price| price.checked_mul(self.quantity).is_some())
            .or(self.avg_price);
        self.state = match order.status {
            OrderStatus::Filled | OrderStatus::Canceled => LegState::Done,
            OrderStatus::Other if ended => LegState::Done,
            _ => LegState::Live,
        };
        if self.state != LegState::Done || self.filled != before {
            self.final_since_ms = None;
        }
        if self.state == LegState::Done {
            self.final_since_ms.get_or_insert(now_ms);
        }
        true
    }
}

impl Ledger {
    fn empty() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            requires: Vec::new(),
            complete_since_ms: clock_ms(),
            trades: Vec::new(),
            disabled: BTreeMap::new(),
        }
    }

    /// The names for what is in it now.
    fn required(&self) -> Vec<String> {
        let ended = self.trades.iter().any(|t| t.ended_by_owner.is_some());
        ended
            .then(|| ENDED_BY_OWNER.to_owned())
            .into_iter()
            .collect()
    }

    fn is_valid(&self) -> bool {
        self.schema_version == SCHEMA_VERSION
            && self.trades.len() <= MAX_TRADES
            && self.trades.iter().all(CopiedTrade::is_valid)
            && self
                .trades
                .iter()
                .enumerate()
                .all(|(i, t)| self.trades[..i].iter().all(|other| other.key() != t.key()))
    }

    pub fn complete_since_ms(&self) -> u64 {
        self.complete_since_ms
    }

    pub fn find(&self, key: &str) -> Option<&CopiedTrade> {
        self.trades.iter().find(|trade| trade.key() == key)
    }

    /// This follow-up was handled before. With `base` an edited version of
    /// one counts as the same message.
    pub fn is_handled(&self, strategy_id: &StrategyId, id: &MessageId, base: bool) -> bool {
        self.trades
            .iter()
            .filter(|trade| trade.strategy_id == *strategy_id)
            .flat_map(|trade| &trade.followups)
            .any(|seen| seen == id || (base && seen.base() == id.base()))
    }

    pub fn is_full(&self) -> bool {
        self.trades.len() >= MAX_TRADES
    }

    pub fn open_keys(&self) -> Vec<String> {
        self.trades
            .iter()
            .filter(|trade| trade.is_open())
            .map(CopiedTrade::key)
            .collect()
    }

    fn realized_since(&self, since_ms: u64) -> Decimal {
        self.trades
            .iter()
            .filter(|trade| trade.closed_at_ms.is_some_and(|at| at > since_ms))
            .filter_map(|trade| trade.realized_pnl)
            .sum()
    }

    pub fn realized_week(&self, now_ms: u64) -> Decimal {
        self.realized_since(now_ms.saturating_sub(WEEK_MS))
    }

    /// See [`AccountStatus`]; the balance is not in the ledger.
    pub fn account(&self, balance: Option<AccountBalance>, now_ms: u64) -> AccountStatus {
        let open = self.trades.iter().filter(|trade| trade.is_open());
        let open_risk: Decimal = open.map(|trade| trade.risk).sum();
        let used = |pnl: Decimal| (-pnl).max(Decimal::ZERO) + open_risk;
        let pnl_24h = self.realized_since(now_ms.saturating_sub(DAY_MS));
        let pnl_7d = self.realized_week(now_ms);
        AccountStatus {
            balance,
            pnl_24h,
            pnl_7d,
            daily_used: used(pnl_24h),
            weekly_used: used(pnl_7d),
        }
    }

    /// Input of the risk checks. All limits count every copied trade of the
    /// environment, whatever its strategy: they share one account. "Today"
    /// and "this week" are the last 24 hours and 7 days, so no calendar
    /// boundary resets a loss.
    pub fn risk_state(
        &self,
        halted: bool,
        equity: Decimal,
        available_balance: Decimal,
        now_ms: u64,
    ) -> Option<RiskState> {
        let day = now_ms.saturating_sub(DAY_MS);
        let mut closed: Vec<(u64, Decimal)> = self
            .trades
            .iter()
            .filter(|trade| trade.filled() > Decimal::ZERO)
            .filter_map(|trade| Some((trade.closed_at_ms?, trade.realized_pnl?)))
            .collect();
        closed.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        let is_loss = |(_, pnl): &&(u64, Decimal)| *pnl < Decimal::ZERO;
        Some(RiskState {
            halted,
            realized_pnl_today: self.realized_since(day),
            realized_pnl_week: self.realized_week(now_ms),
            open_trades: self
                .trades
                .iter()
                .filter(|trade| trade.is_open())
                .map(CopiedTrade::for_risk)
                .collect::<Option<_>>()?,
            trades_today: self
                .trades
                .iter()
                .filter(|trade| trade.opened_at_ms > day)
                .count() as u32,
            consecutive_losses: closed.iter().take_while(is_loss).count() as u32,
            last_loss_at_ms: closed.iter().find(is_loss).map(|(at, _)| *at),
            equity,
            available_balance,
        })
    }

    /// Every open trade, those that appeared after their release, and then the
    /// latest closed ones.
    pub fn status(&self) -> Vec<TradeStatus> {
        let open = self.trades.iter().filter(|trade| trade.is_open());
        let appeared = self.trades.iter().filter(|trade| trade.has_appeared());
        let closed = self.trades.iter().rev();
        let closed = closed.filter(|trade| !trade.is_open() && !trade.has_appeared());
        open.chain(appeared)
            .chain(closed.take(STATUS_CLOSED))
            .map(CopiedTrade::status)
            .collect()
    }
}

/// What a ledger file turned out to be.
enum Found {
    /// The flag: it had more than this broker knows, which was left out.
    Known(Ledger, bool),
    TooNew,
    Damaged,
}

/// Too new is only what says so in a form that this broker knows: a higher
/// version, a name in `requires`, a new word where a fixed set is used, or a
/// new setting in `Strategy`, which refuses what it does not know. Everything
/// else that cannot be read is damaged.
fn read(raw: &Value) -> Found {
    let Some(version) = raw["schema_version"].as_u64() else {
        return Found::Damaged;
    };
    if version > SCHEMA_VERSION.into() {
        return Found::TooNew;
    }
    let requires = raw.get("requires").map_or(&[][..], |names| {
        names.as_array().map_or(&[Value::Null][..], Vec::as_slice)
    });
    if !requires.iter().all(is_word) {
        return Found::Damaged;
    }
    if requires.iter().any(|name| name != ENDED_BY_OWNER) || has_new_word(raw) {
        return Found::TooNew;
    }
    let ledger = Ledger::deserialize(raw).ok().filter(Ledger::is_valid);
    match ledger.and_then(|ledger| Some((serde_json::to_value(&ledger).ok()?, ledger))) {
        Some((known, ledger)) => Found::Known(ledger, has_more(raw, &known)),
        None => Found::Damaged,
    }
}

fn is_word(value: &Value) -> bool {
    value.as_str().is_some_and(|word| {
        let snake = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        !word.is_empty() && word.bytes().all(snake)
    })
}

fn has_new_word(raw: &Value) -> bool {
    fn is_new<T: DeserializeOwned>(value: &Value) -> bool {
        is_word(value) && T::deserialize(value).is_err()
    }
    let ours = json!(Strategy::default());
    let new_setting = |strategy: &Value| {
        is_new::<EntryMode>(&strategy["entry_mode"])
            || is_new::<TrimSome>(&strategy["trim_some"])
            || strategy.as_object().is_some_and(|all| {
                all.keys()
                    .any(|name| ours.get(name).is_none() && is_word(&json!(name)))
            })
    };
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let disabled = raw["disabled"].as_object();
    disabled.is_some_and(|all| all.values().any(is_new::<AutoDisable>))
        || list(&raw["trades"]).iter().any(|trade| {
            new_setting(&trade["strategy"])
                || is_new::<TradePhase>(&trade["phase"])
                || is_new::<TradeIssue>(&trade["issue"])
                || is_new::<Tp1>(&trade["tp1"])
                || is_new::<ReleaseProof>(&trade["ended_by_owner"])
                || ["legs", "exits"].iter().any(|legs| {
                    let legs = list(&trade[legs]);
                    legs.iter().any(|leg| is_new::<LegState>(&leg["state"]))
                })
        })
}

/// Whether `raw` has a field that `known`, read from it, lacks.
fn has_more(raw: &Value, known: &Value) -> bool {
    match (raw, known) {
        (Value::Object(raw), Value::Object(known)) => raw.iter().any(|(name, value)| {
            let known = known.get(name);
            known.is_none_or(|known| has_more(value, known))
        }),
        (Value::Array(raw), Value::Array(known)) => raw
            .iter()
            .zip(known)
            .any(|(raw, known)| has_more(raw, known)),
        _ => false,
    }
}

pub struct LedgerStore {
    dir: PathBuf,
    environment: Environment,
    ledger: Ledger,
    reset: bool,
    too_new: bool,
    newer_fields: bool,
    unpersisted: bool,
}

pub fn ledger_file(environment: Environment) -> String {
    format!("ledger-{}.json", env_name(environment))
}

impl LedgerStore {
    /// A missing or damaged ledger is replaced by an empty one, but only
    /// after `halt` succeeded: an empty ledger next to an environment that is
    /// not halted would hide the open trades. One that is too new stays as it
    /// is, also after `halt`, and is never written.
    pub fn open(
        dir: &Path,
        owner_uid: u32,
        environment: Environment,
        halt: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Self> {
        let name = ledger_file(environment);
        let raw = load::<Value>(dir, &name, owner_uid);
        let found = raw.as_ref().map_or(Found::Damaged, read);
        let too_new = matches!(found, Found::TooNew);
        let newer_fields = matches!(found, Found::Known(_, true));
        let reset = matches!(found, Found::Damaged);
        if newer_fields {
            // The next write leaves them out.
            tracing::warn!(file = name, "the ledger has fields of a newer broker");
            write_atomic(dir, &format!("{name}.newer"), &serde_json::to_vec(&raw)?)?;
        }
        let ledger = match found {
            Found::Known(ledger, _) => ledger,
            Found::TooNew => {
                tracing::error!(file = name, "the ledger is from a newer broker; halted");
                halt()?;
                Ledger::empty()
            }
            Found::Damaged => {
                halt()?;
                set_aside(dir, &name);
                let empty = Ledger::empty();
                write_atomic(dir, &name, &serde_json::to_vec(&empty)?)?;
                empty
            }
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            environment,
            ledger,
            reset,
            too_new,
            newer_fields,
            unpersisted: false,
        })
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    pub fn was_reset(&self) -> bool {
        self.reset
    }

    /// The file is from a newer broker. [`Self::ledger`] is then empty, which
    /// says nothing about the trades.
    pub fn is_too_new(&self) -> bool {
        self.too_new
    }

    pub fn had_newer_fields(&self) -> bool {
        self.newer_fields
    }

    pub fn is_persisted(&self) -> bool {
        !self.unpersisted
    }

    /// Take over when the trade was read, which only memory holds: a pass that
    /// changes nothing else writes nothing.
    pub fn note_reads(&mut self, trade: &CopiedTrade) {
        let key = trade.key();
        if let Some(slot) = self.ledger.trades.iter_mut().find(|t| t.key() == key) {
            slot.read_at_ms = trade.read_at_ms;
            slot.stop_confirmed_at_ms = trade.stop_confirmed_at_ms;
        }
    }

    /// Change the ledger and write it. The change holds in memory even when
    /// the write fails: it describes orders that may exist.
    pub fn update<R>(&mut self, change: impl FnOnce(&mut Ledger) -> R) -> Result<R, BrokerError> {
        if self.too_new {
            return Err(BrokerError::LedgerTooNew);
        }
        let result = change(&mut self.ledger);
        self.ledger.requires = self.ledger.required();
        let written = serde_json::to_vec(&self.ledger)
            .map_err(io::Error::other)
            .and_then(|bytes| {
                if bytes.len() as u64 > MAX_STATE_BYTES {
                    return Err(io::Error::other("ledger too large"));
                }
                write_atomic(&self.dir, &ledger_file(self.environment), &bytes)
            });
        self.unpersisted = written.is_err();
        written.map(|()| result).map_err(|error| {
            tracing::error!(%error, "copier broker ledger write failed");
            BrokerError::StateUnavailable
        })
    }

    /// Move trades closed long ago to `archive-<environment>.jsonl`. One that
    /// appeared after its release stays until nothing of it is left on WEEX.
    pub fn archive(&mut self, now_ms: u64) {
        let old = |trade: &CopiedTrade| {
            let closed = trade.closed_at_ms;
            closed.is_some_and(|at| now_ms.saturating_sub(at) > KEEP_CLOSED_MS)
                && !trade.has_appeared()
        };
        if !self.ledger.trades.iter().any(old) {
            return;
        }
        let lines: Vec<u8> = self
            .ledger
            .trades
            .iter()
            .filter(|trade| old(trade))
            .filter_map(|trade| serde_json::to_vec(trade).ok())
            .flat_map(|mut line| {
                line.push(b'\n');
                line
            })
            .collect();
        // Appended first: a crash in between archives a trade twice, never
        // loses it.
        match self.append_archive(&lines) {
            Ok(()) => {
                let _ = self.update(|ledger| {
                    let gone = ledger.trades.iter().filter(|trade| old(trade));
                    // Opened later than closed when the clock was set back.
                    let latest = gone
                        .flat_map(|trade| [Some(trade.opened_at_ms), trade.closed_at_ms])
                        .flatten()
                        .max();
                    ledger.complete_since_ms = ledger.complete_since_ms.max(latest.unwrap_or(0));
                    ledger.trades.retain(|trade| !old(trade));
                });
            }
            Err(error) => tracing::error!(%error, "copier broker archive write failed"),
        }
    }

    fn append_archive(&self, lines: &[u8]) -> io::Result<()> {
        let path = self
            .dir
            .join(format!("archive-{}.jsonl", env_name(self.environment)));
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.len() > MAX_ARCHIVE_BYTES) {
            fs::rename(&path, path.with_extension("jsonl.1"))?;
        }
        let mut file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        file.write_all(lines)?;
        file.sync_all()
    }
}
