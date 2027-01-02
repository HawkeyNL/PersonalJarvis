//! Order execution for one environment.
//!
//! Everything after an order is sent is driven by one idempotent pass over a
//! trade ([`Trader::sync`]): read the exchange, compare it with the ledger,
//! and take the next step that is missing. Open runs it right after placing
//! its orders, the watchdog repeats it, a restart starts with it, and a
//! flatten is the same pass with the trade marked `closing`. So a crash or
//! an unknown outcome needs no path of its own.
//!
//! Rules this module keeps:
//! - The halt flag, the mandate and its expiry are checked immediately
//!   before every call that can add exposure ([`Trader::may_enter`]).
//!   Stop-losses, closes and cancels are never held back by a halt.
//! - An order is written to the ledger before it is sent. An unknown outcome
//!   is looked up by client order id and never sent again.
//! - Every position is covered by stop-loss orders that were seen on the
//!   exchange; if that cannot be reached the position is closed and the
//!   strategy disabled.
//! - A follow-up sets a goal on the trade (a new stop, no more entries,
//!   closing) and the pass works towards it. A partial close is an order: it
//!   is recorded with its follow-up and sent at most once.
//! - A stop moves by adding the new one first. The old one is cancelled once
//!   the new one is seen to cover the position.
//! - Only positions and orders of copied trades are touched. A trade opens
//!   only on a symbol without any other position or order.

use std::{
    future::Future,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, TryLockError,
    },
    time::{Duration, Instant},
};

use jarvis_copier_risk::{
    evaluate_entry, evaluate_followup, take_profit_orders, weekly_limit_reached, EntryPlan,
    Environment, FollowupPlan, ManagementStep, Mandate, Market, Quote, Reject, RiskState, Signal,
    MAX_CLOCK_SKEW_MS,
};
use jarvis_signal_template::Action;
use jarvis_weex::{
    math::{client_order_id, round_stop, SymbolRules},
    AlgoOrder, CancelTarget, Client, ClientOrderId, Order, OrderRequest, OrderStatus, OrderType,
    PlanType, Position, PositionSide, Symbol, SymbolConfig, TimeInForce, TpSlRequest, WeexError,
    WorkingType,
};
use rust_decimal::Decimal;
use time::OffsetDateTime;
use tokio::sync::Notify;

use crate::{
    ledger::{signal_key, CopiedTrade, LedgerStore, Leg, LegState, TakeProfit, Tp1},
    signed::PinnedKeys,
    state::{now_ms, EnvStore, HaltSwitch, Store},
    symbol_limits, AccountBalance, AutoDisable, BrokerError, FollowupReply, FollowupRequest, Link,
    MessageId, OpenReply, OpenRequest, SkipReason, Skipped, StrategyId, SymbolsReply, TradeIssue,
    TradePhase,
};

pub mod release;

/// Largest accepted difference between the local and the WEEX clock.
const MAX_SKEW_MS: u64 = 2_000;
/// Pages of 100 read from an order list before the read counts as failed.
const MAX_PAGES: u32 = 5;
/// WEEX allows 90 days per history query.
const MAX_HISTORY_MS: u64 = 89 * 86_400_000;
/// Close attempts after which the strategy is disabled. Closing goes on.
const MAX_CLOSE_ATTEMPTS: u32 = 3;
/// Passes a request makes before it leaves the trade to the watchdog.
const REQUEST_PASSES: u32 = 6;
/// Follow-ups one trade takes; their ids stay in the ledger. `close_all` is
/// always taken.
const MAX_FOLLOWUPS: usize = 20;
/// Longest wait after one rate limit, and how many are waited out, while a
/// position has no confirmed stop-loss.
const MAX_RATE_WAIT: Duration = Duration::from_secs(10);
const MAX_RATE_WAITS: u32 = 3;
/// Contracts named in one log line.
const MAX_LOGGED_NAMES: usize = 20;
/// Longest pause of the entry cancels, whatever WEEX asks for.
const MAX_CANCEL_PAUSE: Duration = Duration::from_secs(60);
/// Maintenance margin in percent while WEEX does not give its own. Most of its
/// tiers ask less.
const UNKNOWN_MAINTENANCE_PCT: Decimal = Decimal::TEN;
/// Automatic moves of the stop to the entry after TP1 before giving up.
const MAX_TP1_MOVES: u32 = 5;

/// Waiting times; tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Between two reads while waiting for something to show up.
    pub poll: Duration,
    /// How long a stop-loss attached to the entry may take to appear before
    /// one is placed explicitly.
    pub stop_grace: Duration,
    /// How long an explicit stop-loss or a close may take to be confirmed.
    pub confirm: Duration,
    /// How long an order with an unknown outcome is looked for. WEEX refuses
    /// requests signed more than 30 s ago, so one that is absent this long
    /// after it was sent can no longer arrive.
    pub unresolved: Duration,
    /// How long a filled position must be absent to count as closed when its
    /// exit orders are not found.
    pub gone: Duration,
    /// Watchdog interval, doubled per failed pass up to `max_tick`.
    pub tick: Duration,
    pub max_tick: Duration,
    /// Between two reads of the balance for Status, and between two looks
    /// for trades the owner ended.
    pub balance: Duration,
    /// How long an order must be overdue before the owner may end its trade.
    pub release_stuck: Duration,
    /// Shortest and longest time between the two requests that end it.
    pub release_gap: Duration,
    pub release_valid: Duration,
    /// Longest wait for the risk limits before an entry.
    pub risk_limits: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(500),
            stop_grace: Duration::from_secs(3),
            confirm: Duration::from_secs(5),
            unresolved: Duration::from_secs(120),
            gone: Duration::from_secs(120),
            tick: Duration::from_secs(5),
            max_tick: Duration::from_secs(30),
            balance: Duration::from_secs(60),
            release_stuck: Duration::from_secs(600),
            release_gap: Duration::from_secs(30),
            release_valid: Duration::from_secs(600),
            risk_limits: Duration::from_secs(2),
        }
    }
}

/// One environment's trading state.
pub struct Desk {
    /// See [`crate::Issue::LedgerTooNew`]. Fixed at start; here as well, so a
    /// halt needs no lock to know it.
    pub ledger_too_new: bool,
    pub environment: Environment,
    pub ledger: Mutex<LedgerStore>,
    /// Shared with the store, readable without its lock.
    pub halted: Arc<HaltSwitch>,
    stopping: AtomicBool,
    /// The open trades were reconciled once since the start.
    reconciled: AtomicBool,
    /// One order sequence at a time. ponytail: one lock per environment, so
    /// a slow trade delays the others; lock per symbol if that ever hurts.
    sequence: tokio::sync::Mutex<()>,
    wake: Notify,
    wake_entries: Notify,
    /// The last one with a USDT row. For Status only: every order is sized
    /// on a balance read for it.
    balance: Mutex<Option<AccountBalance>>,
    offer: Mutex<Option<release::Offer>>,
    /// When trades the owner ended were last looked for.
    released_read_ms: AtomicU64,
    pub timing: Timing,
}

impl Desk {
    /// Halts the environment in `store` before its ledger is reset or set
    /// apart as too new; fails when that halt cannot be written.
    pub fn open(
        dir: &Path,
        owner_uid: u32,
        environment: Environment,
        store: &mut Store,
        now: OffsetDateTime,
    ) -> std::io::Result<Self> {
        let env = store.env_mut(environment);
        let ledger = LedgerStore::open(dir, owner_uid, environment, || {
            if !env.state().halt.halted {
                env.halt(false, now);
            }
            if env.halt_state().persisted {
                Ok(())
            } else {
                Err(std::io::Error::other("halt not written"))
            }
        })?;
        Ok(Self {
            environment,
            ledger_too_new: ledger.is_too_new(),
            ledger: Mutex::new(ledger),
            halted: env.halt_switch(),
            stopping: AtomicBool::new(false),
            reconciled: AtomicBool::new(false),
            sequence: tokio::sync::Mutex::new(()),
            wake: Notify::new(),
            wake_entries: Notify::new(),
            balance: Mutex::new(None),
            offer: Mutex::new(None),
            released_read_ms: AtomicU64::new(0),
            timing: Timing::default(),
        })
    }

    pub fn ledger(&self) -> MutexGuard<'_, LedgerStore> {
        self.ledger.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// At start, before anything is served: what rests on a device that is no
    /// longer trusted allows no new entry. The list of devices is read once,
    /// and revoking one restarts the broker.
    pub fn check_signers(
        &self,
        store: &mut EnvStore,
        keys: Option<&PinnedKeys>,
        now: OffsetDateTime,
    ) {
        let Some(keys) = keys.filter(|keys| !keys.is_empty()) else {
            return store.set_signers_unknown();
        };
        let ids = store.untrusted(keys);
        // The reason first: a crash in between is made good by the next start.
        if !ids.is_empty() && !self.ledger_too_new {
            tracing::error!(count = ids.len(), "mandates of untrusted signers disabled");
            let reason = AutoDisable::SignerNotTrusted;
            let noted = self.ledger().update(|ledger| {
                ledger
                    .disabled
                    .extend(ids.into_iter().map(|id| (id, reason)));
            });
            if noted.is_err() {
                store.halt(false, now);
            }
        }
        store.drop_untrusted(keys, now);
    }

    /// The balance as last read.
    pub fn balance(&self) -> Option<AccountBalance> {
        *self.balance.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_reconciled(&self) -> bool {
        self.reconciled.load(Ordering::SeqCst)
    }

    /// Run the watchdog and [`Self::watch_entries`] now instead of at their
    /// next tick.
    pub fn wake(&self) {
        self.wake.notify_one();
        self.wake_entries.notify_one();
    }

    /// No new entries and no further watchdog pass; a sequence in flight
    /// still protects what it opened.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.wake();
    }

    /// Calls `pass` every tick, or when woken, until [`Self::stop`].
    pub async fn watch<F: Future<Output = bool>>(&self, pass: impl Fn() -> F) {
        let mut delay = self.timing.tick;
        while !self.stopping.load(Ordering::SeqCst) {
            delay = if pass().await {
                self.timing.tick
            } else {
                (delay * 2).min(self.timing.max_tick)
            };
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = self.wake.notified() => {}
            }
        }
    }

    /// Calls `cancel` every tick, or when woken, until [`Self::stop`]. Apart
    /// from [`Self::watch`], so a halt never waits for a pass or an Open that
    /// is busy with another trade or waits for WEEX. When `cancel` returns a
    /// wait, WEEX limits our calls: nothing wakes the next round before that
    /// is over, so these rounds do not add calls while a stop-loss waits. A
    /// pass that reaches the trade still tries its cancels once.
    pub async fn watch_entries<F: Future<Output = Option<Duration>>>(
        &self,
        cancel: impl Fn() -> F,
    ) {
        while !self.stopping.load(Ordering::SeqCst) {
            let limited = cancel().await;
            let sleep = tokio::time::sleep(limited.unwrap_or(self.timing.tick));
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    () = &mut sleep => break,
                    () = self.wake_entries.notified() => {
                        if limited.is_none() || self.stopping.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                }
            }
        }
    }
}

const ENTRY_UNREADABLE: WeexError =
    WeexError::OutcomeUnknown("an entry order of a copied trade could not be read");

/// Why an Open sent nothing.
enum Refused {
    Broker(BrokerError),
    Risk(Reject),
}

impl From<BrokerError> for Refused {
    fn from(error: BrokerError) -> Self {
        Self::Broker(error)
    }
}

impl From<Reject> for Refused {
    fn from(reason: Reject) -> Self {
        Self::Risk(reason)
    }
}

impl From<WeexError> for Refused {
    fn from(error: WeexError) -> Self {
        // WEEX errors never carry credentials, headers or bodies.
        tracing::warn!(%error, "WEEX call failed before an entry");
        Self::Broker(match error {
            WeexError::KeyRefused(_) => BrokerError::CredentialsRefused,
            _ => BrokerError::ExchangeUnavailable,
        })
    }
}

/// Executes orders for one environment. `client` belongs to the same
/// environment; for production it exists only while live trading is enabled.
pub struct Trader<'a> {
    pub store: &'a Mutex<Store>,
    pub desk: &'a Desk,
    pub client: &'a Client,
}

/// Finishes what a pass can finish without an exchange client: a flatten
/// with nothing to close.
pub fn pass_without_client(store: &Mutex<Store>, desk: &Desk) -> bool {
    let flatten = flatten_since(store, desk);
    if !desk.ledger_too_new && desk.ledger().ledger().open_keys().is_empty() {
        desk.reconciled.store(true, Ordering::SeqCst);
        finish_flatten(store, desk, flatten);
    }
    true
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// `None` while another thread holds it.
pub(crate) fn try_lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// The halt a pending flatten belongs to. Saves a raised halt first, so a
/// flatten asked with it counts.
fn flatten_since(store: &Mutex<Store>, desk: &Desk) -> Option<u64> {
    let mut store = lock(store);
    let env = store.env_mut(desk.environment);
    env.settle(OffsetDateTime::now_utc());
    let halt = env.state().halt;
    halt.flatten_pending.then_some(halt.since_ms)
}

fn finish_flatten(store: &Mutex<Store>, desk: &Desk, since_ms: Option<u64>) {
    if let Some(since_ms) = since_ms {
        if desk.ledger().ledger().open_keys().is_empty() {
            let _ = lock(store).env_mut(desk.environment).flatten_done(since_ms);
        }
    }
}

pub(crate) fn clock_ms() -> u64 {
    now_ms(OffsetDateTime::now_utc())
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

fn isolated_at(config: &SymbolConfig, leverage: u32) -> bool {
    let wanted = Some(Decimal::from(leverage));
    config.margin_type == "ISOLATED"
        && config.isolated_long_leverage == wanted
        && config.isolated_short_leverage == wanted
}

impl Trader<'_> {
    // ---- gates ----

    /// Last check before a call that can add exposure. The lock-free halt
    /// flag comes last, so nothing but the call itself follows it.
    fn may_enter(&self, strategy_id: &StrategyId, mandate: &Mandate) -> Result<(), Refused> {
        let current = self.mandate(strategy_id);
        if current.as_ref() != Some(mandate) {
            return Err(BrokerError::StrategyDisabled.into());
        }
        if clock_ms() >= mandate.expires_at_ms {
            return Err(Reject::Expired.into());
        }
        if self.desk.halted.is_up() || self.desk.stopping.load(Ordering::SeqCst) {
            return Err(Reject::Halted.into());
        }
        Ok(())
    }

    /// The strategy's mandate while the strategy is enabled.
    fn mandate(&self, strategy_id: &StrategyId) -> Option<Mandate> {
        let mut store = lock(self.store);
        let record = store.env_mut(self.desk.environment).enabled(strategy_id)?;
        Some(record.mandate.clone())
    }

    /// Resting entry orders stay only while a new entry would be allowed: a
    /// fill after a halt or outside the mandate would be an unauthorised
    /// entry. Of the mandate only its end and its instruments count here: a
    /// tighter limit applies to new entries, because one that already rests
    /// was sized and budgeted under the limits of its time.
    fn may_rest(&self, trade: &CopiedTrade) -> bool {
        !self.desk.halted.is_up() && self.mandate_allows(&mut lock(self.store), trade)
    }

    fn mandate_allows(&self, store: &mut Store, trade: &CopiedTrade) -> bool {
        let store = store.env_mut(self.desk.environment);
        store.enabled(&trade.strategy_id).is_some_and(|record| {
            clock_ms() < record.mandate.expires_at_ms
                && record.mandate.instruments.contains(&trade.symbol)
        })
    }

    // ---- ledger ----

    /// Write the trade. When that fails the environment is halted (in memory
    /// at least) and false is returned: send no new order then.
    fn save(&self, trade: &CopiedTrade) -> bool {
        let key = trade.key();
        let written = self.desk.ledger().update(|ledger| {
            match ledger.trades.iter_mut().find(|t| t.key() == key) {
                Some(slot) => *slot = trade.clone(),
                None => ledger.trades.push(trade.clone()),
            }
        });
        if written.is_err() {
            self.halt();
        }
        written.is_ok()
    }

    fn halt(&self) {
        lock(self.store)
            .env_mut(self.desk.environment)
            .halt(false, OffsetDateTime::now_utc());
        self.desk.wake();
    }

    /// Disable a strategy until the owner signs a new mandate. When that
    /// cannot be written, halt the whole environment.
    fn auto_disable(&self, strategy_id: &StrategyId, reason: AutoDisable) {
        // Also while the signers are not known: see `EnvStore::enabled`.
        let is_enabled = {
            let mut store = lock(self.store);
            let strategies = &store.env_mut(self.desk.environment).state().strategies;
            strategies.get(strategy_id).is_some_and(|r| r.enabled)
        };
        if !is_enabled {
            return;
        }
        tracing::error!(?reason, "copier strategy disabled by the broker");
        let noted = self
            .desk
            .ledger()
            .update(|ledger| ledger.disabled.insert(strategy_id.clone(), reason));
        let disabled = lock(self.store)
            .env_mut(self.desk.environment)
            .disable(strategy_id, OffsetDateTime::now_utc());
        if noted.is_err() || disabled.is_err() {
            self.halt();
        }
        self.desk.wake();
    }

    // ---- open ----

    pub async fn open(&self, request: &OpenRequest) -> Result<OpenReply, BrokerError> {
        let _sequence = self.desk.sequence.lock().await;
        let key = signal_key(&request.strategy_id, &request.message_id);
        {
            let mut store = lock(self.store);
            let state = store.env_mut(self.desk.environment).state();
            if !state.strategies.contains_key(&request.strategy_id) {
                return Err(BrokerError::UnknownStrategy);
            }
        }
        if let Some(trade) = self.desk.ledger().ledger().find(&key) {
            let trade = Box::new(trade.status());
            return Ok(OpenReply::Duplicate { trade });
        }
        match self.open_new(request, &key).await {
            Ok(trade) => Ok(OpenReply::Accepted {
                trade: Box::new(trade.status()),
            }),
            Err(Refused::Broker(error)) => Err(error),
            Err(Refused::Risk(reason)) => {
                if reason.auto_disable() {
                    self.auto_disable(&request.strategy_id, AutoDisable::WeeklyLimit);
                }
                Ok(OpenReply::Rejected { reason })
            }
        }
    }

    async fn open_new(&self, request: &OpenRequest, key: &str) -> Result<CopiedTrade, Refused> {
        let Some(mandate) = self.mandate(&request.strategy_id) else {
            let mut store = lock(self.store);
            let env = store.env_mut(self.desk.environment);
            return Err(match env.are_signers_unknown() {
                true => BrokerError::TrustedKeysMissing,
                false => BrokerError::StrategyDisabled,
            }
            .into());
        };
        if !self.desk.is_reconciled() {
            return Err(BrokerError::NotReconciled.into());
        }
        self.may_enter(&request.strategy_id, &mandate)?;
        if self.desk.ledger().ledger().is_full() {
            return Err(BrokerError::StateUnavailable.into());
        }
        let latest = clock_ms().saturating_add(MAX_CLOCK_SKEW_MS);
        if request
            .edited_at_ms
            .is_some_and(|at| at < request.posted_at_ms || at > latest)
        {
            return Err(BrokerError::InvalidRequest.into());
        }
        // Checked before the symbol is used in a query.
        if !mandate.instruments.contains(&request.intent.instrument) {
            return Err(Reject::InstrumentNotAllowed.into());
        }
        let symbol = Symbol::new(&request.intent.instrument)?;
        let signal = Signal {
            key: key.to_owned(),
            channel: request.strategy_id.as_str().to_owned(),
            posted_at_ms: request.posted_at_ms,
            intent: request.intent.clone(),
        };

        // Checked again on the live price. Here so an old signal is refused
        // for good, also when WEEX does not answer.
        if clock_ms().saturating_sub(request.posted_at_ms) > mandate.max_signal_age_ms {
            return Err(Reject::SignalTooOld.into());
        }

        self.check_clock().await?;
        self.check_symbol_unused(&symbol).await?;
        let rules = self.rules(&symbol).await?;
        let (equity, available) = self.equity().await?;
        let taker_fee = rules.taker_fee;
        let maintenance = self.maintenance(&mandate, &rules, available).await?;
        let plan = self
            .prepare(
                request,
                &mandate,
                &signal,
                &symbol,
                rules,
                maintenance.unwrap_or(UNKNOWN_MAINTENANCE_PCT),
                equity,
                available,
            )
            .await?;

        let mut trade = CopiedTrade {
            strategy_id: request.strategy_id.clone(),
            message_id: request.message_id.clone(),
            posted_at_ms: request.posted_at_ms,
            edited_at_ms: request.edited_at_ms,
            opened_at_ms: clock_ms(),
            symbol: symbol.to_string(),
            side: plan.position_side,
            strategy: mandate.strategy.clone(),
            stop_loss: plan.stop_loss,
            new_stop: None,
            old_stops: Vec::new(),
            tp1: Tp1::Waiting,
            tp1_moves: 0,
            late_stop: false,
            read_since_start: true,
            read_at_ms: None,
            stop_confirmed_at_ms: None,
            tps: request.intent.tps.clone(),
            risk: plan.risk,
            taker_fee,
            phase: TradePhase::Open,
            legs: plan
                .legs
                .iter()
                .map(|leg| Leg {
                    client_order_id: leg.new_client_order_id.to_string(),
                    price: leg.price.unwrap_or_default(),
                    quantity: leg.quantity,
                    immediate: leg.time_in_force == Some(TimeInForce::Ioc),
                    state: LegState::Planned,
                    sent_at_ms: 0,
                    created_ms: 0,
                    final_since_ms: None,
                    unread_since_ms: None,
                    cancel_answered_ms: None,
                    order_id: None,
                    filled: Decimal::ZERO,
                    avg_price: None,
                })
                .collect(),
            leverage: Some(plan.leverage),
            weex_maintenance_margin_pct: maintenance,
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
        };
        self.place_legs(&mut trade, &plan, &mandate).await;

        self.settle(&mut trade).await;
        Ok(trade)
    }

    /// Repeat the pass until nothing is in motion, a few times at most; the
    /// watchdog goes on from there.
    async fn settle(&self, trade: &mut CopiedTrade) {
        for pass in 0..REQUEST_PASSES {
            if pass > 0 {
                tokio::time::sleep(self.desk.timing.poll).await;
            }
            if matches!(self.sync(trade).await, Ok(true)) {
                break;
            }
        }
        self.desk.wake();
    }

    async fn check_clock(&self) -> Result<(), Refused> {
        let before = clock_ms();
        let server = self.client.server_time().await?;
        let after = clock_ms();
        if server.saturating_add(MAX_SKEW_MS) < before || server > after.saturating_add(MAX_SKEW_MS)
        {
            return Err(BrokerError::ClockSkew.into());
        }
        Ok(())
    }

    /// WEEX merges same-side orders into one position and leverage applies
    /// to both sides, so a copied trade needs the symbol to itself. This is
    /// also what makes everything found on the symbol later attributable.
    async fn check_symbol_unused(&self, symbol: &Symbol) -> Result<(), Refused> {
        let positions = self.client.positions().await?;
        let held = positions
            .iter()
            .any(|p| p.symbol == symbol.as_str() && !p.size.is_zero());
        if held
            || !self.client.open_orders(Some(symbol), 0).await?.is_empty()
            || !self
                .client
                .open_algo_orders(Some(symbol), 1)
                .await?
                .is_empty()
        {
            return Err(BrokerError::SymbolInUse.into());
        }
        Ok(())
    }

    async fn rules(&self, symbol: &Symbol) -> Result<SymbolRules, Refused> {
        let info = self.client.exchange_info(Some(symbol)).await?;
        info.symbols
            .iter()
            .find(|info| info.symbol == symbol.as_str())
            .and_then(|info| SymbolRules::try_from(info).ok())
            .ok_or(Reject::SymbolRulesMissing.into())
    }

    /// Equity (an unrealised loss counts, a gain does not) and free balance.
    async fn equity(&self) -> Result<(Decimal, Decimal), WeexError> {
        let balances = self.client.balances().await?;
        let usdt = balances.iter().find(|b| b.asset == "USDT").and_then(|b| {
            let unrealized = b.unrealize_pnl.unwrap_or_default().min(Decimal::ZERO);
            Some((b.balance.checked_add(unrealized)?, b.available_balance))
        });
        let Some((equity, available)) = usdt else {
            // Nothing is sized on zero.
            tracing::warn!("no usable USDT balance in the reply");
            return Ok((Decimal::ZERO, Decimal::ZERO));
        };
        *self.desk.balance.lock().unwrap_or_else(|e| e.into_inner()) = Some(AccountBalance {
            equity,
            available,
            read_at_ms: clock_ms(),
        });
        Ok((equity, available))
    }

    /// Contracts the broker can copy to; others are left out. An error when
    /// there are some and none can be read.
    pub async fn symbols(&self) -> Result<SymbolsReply, BrokerError> {
        let info = self.client.exchange_info(None).await.map_err(|error| {
            tracing::warn!(%error, "contract list not read");
            BrokerError::ExchangeUnavailable
        })?;
        let (mut symbols, mut unsupported) = (Vec::new(), Vec::new());
        for info in &info.symbols {
            match SymbolRules::try_from(info) {
                Ok(rules) => symbols.push(symbol_limits(rules)),
                Err(_) => unsupported.push(info.symbol.chars().take(32).collect()),
            }
        }
        for (why, names) in [
            ("unreadable", &info.unreadable),
            ("unsupported", &unsupported),
        ] {
            if !names.is_empty() {
                let first: &[String] = &names[..names.len().min(MAX_LOGGED_NAMES)];
                tracing::warn!(why, count = names.len(), ?first, "contracts left out");
            }
        }
        if info.symbols.is_empty() && !info.unreadable.is_empty() {
            return Err(BrokerError::ExchangeUnavailable);
        }
        Ok(SymbolsReply { symbols })
    }

    /// Read the balance for Status, now and then once a minute, whether that
    /// works or not. Apart from the passes and orders, so a slow or refused
    /// read never holds one up.
    pub async fn watch_balance(&self) {
        loop {
            if let Err(error) = self.equity().await {
                tracing::warn!(%error, "balance not read");
            }
            tokio::time::sleep(self.desk.timing.balance).await;
        }
    }

    /// The maintenance margin WEEX asks for the largest position that the free
    /// balance and the allowed leverage permit, in percent. A short grows in
    /// value up to its stop, so the widest stop is added. `None` when WEEX does
    /// not give it in time and as documented: the entry then counts with
    /// [`UNKNOWN_MAINTENANCE_PCT`]. In production it is refused instead.
    async fn maintenance(
        &self,
        mandate: &Mandate,
        rules: &SymbolRules,
        available: Decimal,
    ) -> Result<Option<Decimal>, Refused> {
        let leverage = mandate.max_leverage.min(rules.max_leverage);
        let grown = Decimal::ONE + mandate.sl_max_distance_pct / Decimal::ONE_HUNDRED;
        let largest = grown
            .checked_mul(Decimal::from(leverage))
            .and_then(|times| available.checked_mul(times));
        let read = self.client.risk_limits(&rules.symbol);
        let known = match tokio::time::timeout(self.desk.timing.risk_limits, read).await {
            Ok(Ok(limits)) => largest.and_then(|largest| limits.maintenance_pct(largest)),
            Ok(Err(error)) => {
                tracing::warn!(%error, "maintenance margin not read");
                None
            }
            Err(_) => {
                tracing::warn!("maintenance margin not read in time");
                None
            }
        };
        if known.is_none() && self.desk.environment == Environment::Production {
            return Err(BrokerError::ExchangeUnavailable.into());
        }
        Ok(known)
    }

    /// Evaluate the signal and set isolated margin and leverage. Setting them
    /// takes time, so the signal is evaluated again on a fresh quote after
    /// every change; the returned plan matches what WEEX has confirmed.
    #[allow(clippy::too_many_arguments)]
    async fn prepare(
        &self,
        request: &OpenRequest,
        mandate: &Mandate,
        signal: &Signal,
        symbol: &Symbol,
        rules: SymbolRules,
        maintenance: Decimal,
        equity: Decimal,
        available: Decimal,
    ) -> Result<EntryPlan, Refused> {
        let environment = self.client.environment();
        let mut config = self.client.symbol_config(symbol).await?;
        for _ in 0..3 {
            // In separated mode every order opens a position of its own.
            if config.separated_type != "COMBINED" {
                return Err(BrokerError::PositionMode.into());
            }
            let ticker = self.client.book_ticker(symbol).await?;
            let market = Market {
                environment,
                quote: Quote {
                    bid: ticker.bid_price,
                    ask: ticker.ask_price,
                },
                taker_fee: rules.taker_fee,
                rules: Some(rules.clone()),
                maintenance_margin_pct: Some(maintenance),
            };
            let now = clock_ms();
            let state = self.risk_state(equity, available, now)?;
            let plan = evaluate_entry(mandate, &state, signal, &market, now)?;
            if isolated_at(&config, plan.leverage) {
                return Ok(plan);
            }
            // Outcomes are judged by reading the configuration back.
            if config.margin_type != "ISOLATED" {
                self.may_enter(&request.strategy_id, mandate)?;
                if let Err(error) = self.client.set_isolated_margin(symbol).await {
                    tracing::warn!(%error, "setting isolated margin failed");
                }
            }
            self.may_enter(&request.strategy_id, mandate)?;
            if let Err(error) = self
                .client
                .set_isolated_leverage(symbol, plan.leverage)
                .await
            {
                tracing::warn!(%error, "setting leverage failed");
            }
            config = self.client.symbol_config(symbol).await?;
        }
        Err(BrokerError::ExchangeUnavailable.into())
    }

    fn risk_state(
        &self,
        equity: Decimal,
        available: Decimal,
        now: u64,
    ) -> Result<RiskState, Reject> {
        let halted = self.desk.halted.is_up();
        let ledger = self.desk.ledger();
        ledger
            .ledger()
            .risk_state(halted, equity, available, now)
            .ok_or(Reject::InvalidState)
    }

    /// Send the legs in order. Stops at the first leg that is not confirmed:
    /// no further order goes out while one is unknown.
    async fn place_legs(&self, trade: &mut CopiedTrade, plan: &EntryPlan, mandate: &Mandate) {
        for (i, order) in plan.legs.iter().enumerate() {
            trade.legs[i].state = LegState::Sent;
            trade.legs[i].sent_at_ms = clock_ms();
            if !self.save(trade) || self.may_enter(&trade.strategy_id, mandate).is_err() {
                trade.legs[i].state = LegState::NotPlaced;
                break;
            }
            match self.client.place_order(order).await {
                Ok(ack) => {
                    trade.legs[i].state = LegState::Live;
                    trade.legs[i].order_id = Some(ack.order_id);
                }
                Err(error) => {
                    tracing::warn!(%error, "entry order not confirmed");
                    if error.definitely_not_executed() {
                        trade.legs[i].state = LegState::NotPlaced;
                        trade.issue = Some(TradeIssue::EntryRejected);
                    }
                    break;
                }
            }
        }
        drop_planned(trade);
        self.save(trade);
    }

    // ---- follow-ups ----

    /// Carry out a follow-up on the trade it names. It only lowers risk, so
    /// it also works for a disabled strategy and an expired mandate. During a
    /// halt only a partial close is left out: that is a new order.
    pub async fn followup(&self, request: &FollowupRequest) -> Result<FollowupReply, BrokerError> {
        let actions = &request.actions;
        let repeated = actions.iter().enumerate().any(|(i, action)| {
            let kind = std::mem::discriminant(action);
            let earlier = &actions[..i];
            earlier.iter().any(|a| std::mem::discriminant(a) == kind)
        });
        if actions.is_empty()
            || repeated
            || request.posted_at_ms > clock_ms().saturating_add(MAX_CLOCK_SKEW_MS)
        {
            return Err(BrokerError::InvalidRequest);
        }
        let _sequence = self.desk.sequence.lock().await;
        let known = lock(self.store)
            .env_mut(self.desk.environment)
            .state()
            .strategies
            .contains_key(&request.strategy_id);
        // The mandates are gone after a reset of the state, which must not
        // leave a trade without its follow-ups: it holds its own settings.
        let has_trade = || {
            let ledger = self.desk.ledger();
            let mut trades = ledger.ledger().trades.iter();
            trades.any(|trade| trade.is_open() && trade.strategy_id == request.strategy_id)
        };
        if !known && !has_trade() {
            return Err(BrokerError::UnknownStrategy);
        }
        if !self.desk.is_reconciled() {
            return Err(BrokerError::NotReconciled);
        }
        let mut trade = {
            let ledger = self.desk.ledger();
            let ledger = ledger.ledger();
            // An edited "close 50%" must not close another 50%. The id of an
            // edit or deletion of the signal itself names one change of it.
            let message = matches!(request.link, Link::Reply | Link::LastSignal);
            if ledger.is_handled(&request.strategy_id, &request.message_id, message) {
                return Ok(FollowupReply::Duplicate);
            }
            let key = signal_key(&request.strategy_id, &request.target_message_id);
            let Some(trade) = ledger.find(&key).filter(|t| t.phase == TradePhase::Open) else {
                return Ok(FollowupReply::NoOpenTrade);
            };
            let alone = ledger.trades.iter().all(|other| {
                !other.is_open() || other.strategy_id != trade.strategy_id || other.key() == key
            });
            if request.link == Link::LastSignal && !alone {
                return Ok(FollowupReply::NotUnique);
            }
            trade.clone()
        };
        if request.posted_at_ms < trade.posted_at_ms {
            return Err(BrokerError::InvalidRequest);
        }

        let mut skipped = Vec::new();
        let mut wanted = Vec::new();
        for &action in actions {
            let allowed = match request.link {
                Link::Reply | Link::LastSignal => true,
                Link::Edit => matches!(action, Action::UpdateSl(_) | Action::Cancel),
                Link::Delete => action == Action::Cancel,
            };
            let reason = if !allowed {
                SkipReason::NotAllowedForLink
            } else if trade.followups.len() >= MAX_FOLLOWUPS
                && matches!(action, Action::ClosePartial(_))
            {
                // Not remembered means not safe to repeat. The other actions
                // are: they do nothing twice.
                SkipReason::TooManyFollowups
            } else {
                wanted.push(action);
                continue;
            };
            skipped.push(Skipped { action, reason });
        }

        let mut partial = false;
        let before;
        if wanted.contains(&Action::CloseAll) {
            // Needs no price, so an unreadable market does not hold it up.
            before = trade.clone();
            trade.phase = TradePhase::Closing;
            let others = wanted.iter().filter(|action| **action != Action::CloseAll);
            skipped.extend(others.map(|&action| Skipped {
                action,
                reason: SkipReason::ClosingAll,
            }));
        } else {
            if !wanted.is_empty() {
                self.sync(&mut trade)
                    .await
                    .map_err(|_| BrokerError::ExchangeUnavailable)?;
                if trade.phase != TradePhase::Open {
                    return Ok(FollowupReply::NoOpenTrade);
                }
            }
            before = trade.clone();
            partial = self
                .set_goals(&mut trade, &wanted, &request.message_id, &mut skipped)
                .await?;
        }
        // One whose link allows nothing never does anything, so it takes no
        // place either.
        if !wanted.is_empty() && trade.followups.len() < MAX_FOLLOWUPS {
            trade.followups.push(request.message_id.clone());
        }
        if !self.save(&trade) {
            // Not carried out, and the ledger in memory must not say so.
            self.save(&before);
            return Err(BrokerError::StateUnavailable);
        }
        if partial {
            self.send_partial_close(&mut trade).await;
        }
        if !wanted.is_empty() {
            self.settle(&mut trade).await;
        }
        Ok(FollowupReply::Applied {
            trade: Box::new(trade.status()),
            skipped,
        })
    }

    /// Turn actions into goals on the trade. True when the last of
    /// [`CopiedTrade::exits`] is a new partial close that still has to be
    /// sent.
    async fn set_goals(
        &self,
        trade: &mut CopiedTrade,
        actions: &[Action],
        message_id: &MessageId,
        skipped: &mut Vec<Skipped>,
    ) -> Result<bool, BrokerError> {
        let mut usable = Vec::new();
        for &action in actions {
            let partial = matches!(action, Action::ClosePartial(_));
            // First: one that is skipped anyway does not hold up the others.
            let halted = partial && self.desk.halted.is_up();
            if partial && !halted && trade.exit_pending() {
                // The quantity is a share of what the previous one leaves.
                return Err(BrokerError::Busy);
            }
            if partial && !halted && trade.remaining > Decimal::ZERO && !trade.is_mixed() {
                self.check_share(trade)
                    .await
                    .map_err(|_| BrokerError::ExchangeUnavailable)?;
            }
            let other_stop = match action {
                Action::UpdateSl(stop) if trade.remaining.is_zero() && trade.has_pending() => {
                    self.changes_stop(trade, stop).await?
                }
                _ => None,
            };
            let reason = if let Some(stop) = other_stop {
                trade.cancel_entries = true;
                // For what fills before the cancel, when that lowers its risk.
                // A stop past an entry is a mistake: the old one stays.
                if is_tighter(trade, stop) && is_before_entries(trade, stop) {
                    move_stop_to(trade, stop);
                }
                SkipReason::EntryCancelled
            } else if trade.remaining.is_zero() && action != Action::Cancel {
                SkipReason::NoPosition
            } else if partial && trade.is_mixed() {
                SkipReason::ForeignQuantity
            } else if halted {
                SkipReason::Risk(Reject::Halted)
            } else {
                usable.push(action);
                continue;
            };
            skipped.push(Skipped { action, reason });
        }
        if usable.is_empty() {
            return Ok(false);
        }
        let (plan, price) = self
            .plan(trade, &usable)
            .await
            .map_err(|_| BrokerError::ExchangeUnavailable)?;
        skipped.extend(plan.skipped.iter().map(|&(action, reason)| Skipped {
            action,
            reason: SkipReason::Risk(reason),
        }));
        let mut partial = false;
        for step in plan.steps {
            match step {
                ManagementStep::CancelEntry { .. } => trade.cancel_entries = true,
                ManagementStep::MoveSl { stop_loss, .. } => move_stop_to(trade, stop_loss),
                ManagementStep::Close { .. } => trade.phase = TradePhase::Closing,
                ManagementStep::ClosePartial { quantity, .. } => {
                    let name = format!("exit:{}", message_id.as_str());
                    trade.exits.push(Leg {
                        client_order_id: client_order_id(&trade.key(), &name).to_string(),
                        price,
                        quantity,
                        immediate: true,
                        state: LegState::Sent,
                        sent_at_ms: clock_ms(),
                        created_ms: 0,
                        final_since_ms: None,
                        unread_since_ms: None,
                        cancel_answered_ms: None,
                        order_id: None,
                        filled: Decimal::ZERO,
                        avg_price: None,
                    });
                    partial = true;
                }
                // The pass does this once the position is gone.
                ManagementStep::CancelConditional { .. } => {}
            }
        }
        Ok(partial)
    }

    /// `stop` as WEEX takes it, when that is not the stop the trade has.
    async fn changes_stop(
        &self,
        trade: &CopiedTrade,
        stop: Decimal,
    ) -> Result<Option<Decimal>, BrokerError> {
        let symbol = Symbol::new(&trade.symbol).map_err(|_| BrokerError::InvalidRequest)?;
        let rules = self.rules(&symbol).await;
        let rules = rules.map_err(|_| BrokerError::ExchangeUnavailable)?;
        let stop = round_stop(trade.side, stop, rules.price_precision);
        Ok((stop != trade.stop_loss).then_some(stop))
    }

    /// Before a partial close is sized, right after a pass that could read
    /// everything: is the position still ours? When it holds more than the
    /// exits leave, the positions are read once more, because an exit may
    /// have come after they were read. What is still too much then marks the
    /// trade as mixed.
    async fn check_share(&self, trade: &mut CopiedTrade) -> Result<(), WeexError> {
        let symbol = Symbol::new(&trade.symbol)?;
        if !self.cap_at_exits(trade, &symbol, true).await? {
            self.observe(trade, &symbol).await?;
        }
        Ok(())
    }

    /// The steps for a trade at the live price, and that price.
    async fn plan(
        &self,
        trade: &CopiedTrade,
        actions: &[Action],
    ) -> Result<(FollowupPlan, Decimal), Refused> {
        let symbol = Symbol::new(&trade.symbol)?;
        let rules = self.rules(&symbol).await?;
        let ticker = self.client.book_ticker(&symbol).await?;
        let quote = Quote {
            bid: ticker.bid_price,
            ask: ticker.ask_price,
        };
        let state = trade.for_risk().ok_or(Reject::InvalidState)?;
        let plan = evaluate_followup(&trade.strategy, &state, actions, &rules, quote)?;
        Ok((plan, quote.bid))
    }

    /// Send the last partial close; the ledger already has it as sent. It is
    /// reduce-only, so it can never open or turn a position.
    async fn send_partial_close(&self, trade: &mut CopiedTrade) {
        let Ok(symbol) = Symbol::new(&trade.symbol) else {
            return;
        };
        let (side, position_side) = (trade.exit_side(), trade.side);
        let Some(exit) = trade.exits.last_mut() else {
            return;
        };
        let Ok(new_client_order_id) = ClientOrderId::new(&exit.client_order_id) else {
            return;
        };
        let request = OrderRequest {
            symbol,
            side,
            position_side,
            order_type: OrderType::Market,
            time_in_force: None,
            quantity: exit.quantity,
            price: None,
            new_client_order_id,
            tp_trigger_price: None,
            sl_trigger_price: None,
            tp_working_type: None,
            sl_working_type: None,
            reduce_only: true,
        };
        let refused = if self.desk.halted.is_up() {
            true
        } else {
            match self.client.place_order(&request).await {
                Ok(ack) => {
                    exit.state = LegState::Live;
                    exit.order_id = Some(ack.order_id);
                    false
                }
                Err(error) => {
                    tracing::warn!(%error, "partial close not confirmed");
                    error.definitely_not_executed()
                }
            }
        };
        if refused {
            exit.state = LegState::NotPlaced;
            trade.issue = Some(TradeIssue::PartialCloseFailed);
        }
        self.save(trade);
    }

    // ---- reconcile ----

    /// One watchdog pass over every open trade. False when something could
    /// not be read.
    pub async fn pass(&self) -> bool {
        let _sequence = self.desk.sequence.lock().await;
        let flatten = flatten_since(self.store, self.desk);
        let mut ok = true;
        let keys = self.desk.ledger().ledger().open_keys();
        for key in keys {
            let trade = self.desk.ledger().ledger().find(&key).cloned();
            let Some(mut trade) = trade else { continue };
            // Never sent: a crash came between planning and sending.
            drop_planned(&mut trade);
            if flatten.is_some() {
                trade.phase = TradePhase::Closing;
            }
            if let Err(error) = self.sync(&mut trade).await {
                tracing::warn!(%error, "copied trade not reconciled");
                ok = false;
            }
        }
        if ok {
            self.desk.reconciled.store(true, Ordering::SeqCst);
        }
        finish_flatten(self.store, self.desk, flatten);
        if let Err(error) = self.check_weekly_limit().await {
            tracing::warn!(%error, "weekly limit not checked");
            ok = false;
        }
        if let Err(error) = self.cancel_late_stops().await {
            tracing::warn!(%error, "late stop-loss orders not checked");
        }
        if let Err(error) = self.watch_released().await {
            tracing::warn!(%error, "trades ended by the owner not looked for");
        }
        self.desk.ledger().archive(clock_ms());
        ok
    }

    /// Cancel resting entries that a halt, a flatten or the mandate no longer
    /// allows, for all trades, without reading WEEX first and without waiting
    /// for a sequence in flight: neither may keep an entry open. The next
    /// pass reads the outcome. Ends at the first rate limit and returns how
    /// long WEEX wants us to wait. A halt also ends the wait for the store
    /// lock, which a stuck write can hold; a flatten always comes with a halt.
    pub async fn cancel_unwanted_entries(&self) -> Option<Duration> {
        let mut trades = self.desk.ledger().ledger().trades.clone();
        trades.retain(CopiedTrade::has_pending);
        let allowed: Vec<bool> = loop {
            if self.desk.halted.is_up() {
                break vec![false; trades.len()];
            }
            if let Some(mut store) = try_lock(self.store) {
                let allows = |trade| self.mandate_allows(&mut store, trade);
                break trades.iter().map(allows).collect();
            }
            tokio::time::sleep(self.desk.timing.poll).await;
        };
        for (trade, allowed) in trades.iter().zip(allowed) {
            let unwanted = trade.phase == TradePhase::Closing
                || trade.cancel_entries
                || self.desk.halted.is_up()
                || !allowed;
            if unwanted {
                match self.cancel_entries(trade).await {
                    Ok(Cancels { limited: None, .. }) => {}
                    Ok(Cancels { limited, .. }) => return limited,
                    Err(error) => tracing::warn!(%error, "entries not cancelled"),
                }
            }
        }
        None
    }

    async fn check_weekly_limit(&self) -> Result<(), WeexError> {
        let now = clock_ms();
        // The balance only matters once there is a loss.
        if self.desk.ledger().ledger().realized_week(now) >= Decimal::ZERO {
            return Ok(());
        }
        let (equity, available) = self.equity().await?;
        let Ok(state) = self.risk_state(equity, available, now) else {
            return Ok(());
        };
        let enabled: Vec<(StrategyId, Mandate)> = lock(self.store)
            .env_mut(self.desk.environment)
            .state()
            .strategies
            .iter()
            .filter(|(_, record)| record.enabled)
            .map(|(id, record)| (id.clone(), record.mandate.clone()))
            .collect();
        for (id, mandate) in enabled {
            if weekly_limit_reached(&mandate, &state) {
                self.auto_disable(&id, AutoDisable::WeeklyLimit);
            }
        }
        Ok(())
    }

    /// Bring one trade a step closer to its goal: entries resolved, position
    /// fully covered by stops, take-profits placed; or, when `closing`,
    /// everything gone. True when nothing is left to do for now. The ledger
    /// is written whenever the trade changed, also on an error.
    async fn sync(&self, trade: &mut CopiedTrade) -> Result<bool, WeexError> {
        let result = self.sync_steps(trade).await;
        // Compared with what is written, not with the state before: the steps
        // write in between.
        let written = {
            let mut ledger = self.desk.ledger();
            ledger.note_reads(trade);
            ledger.ledger().find(&trade.key()) == Some(&*trade)
        };
        if !written {
            self.save(trade);
        }
        result
    }

    async fn sync_steps(&self, trade: &mut CopiedTrade) -> Result<bool, WeexError> {
        if !trade.is_open() {
            return Ok(true);
        }
        let symbol = Symbol::new(&trade.symbol)?;
        // Not later than the reads below.
        let started = clock_ms();
        let mut fresh = self.observe(trade, &symbol).await?;

        // A position that is gone ends the trade: what fills later is closed.
        let gone = if trade.remaining.is_zero() && trade.own_qty > Decimal::ZERO {
            let exits = self.exits(trade, &symbol).await?;
            let absent = trade
                .absent_since_ms
                .map_or(0, |since| clock_ms().saturating_sub(since));
            if exits.0 < trade.filled() && absent < millis(self.desk.timing.gone) {
                // Possibly just not listed yet.
                if !self.may_rest(trade) || trade.phase == TradePhase::Closing {
                    self.cancel_entries(trade).await?;
                }
                return Ok(false);
            }
            trade.phase = TradePhase::Closing;
            trade.own_qty = Decimal::ZERO;
            trade.held_qty = Decimal::ZERO;
            trade.count_gone();
            trade.position_id = None;
            trade.absent_since_ms = None;
            trade.protected_qty = Decimal::ZERO;
            true
        } else {
            false
        };

        let cancel =
            trade.phase == TradePhase::Closing || trade.cancel_entries || !self.may_rest(trade);
        if !cancel {
            for leg in &mut trade.legs {
                leg.cancel_answered_ms = None;
            }
        } else if trade.has_pending() {
            let answered = self.cancel_entries(trade).await?.answered;
            for &i in &answered {
                trade.legs[i]
                    .cancel_answered_ms
                    .get_or_insert_with(clock_ms);
            }
            // It may have filled up to the cancel.
            fresh = self.observe(trade, &symbol).await?;
            // Still working long after the first answer, and after another
            // one now: an outage in between does not count against it. It
            // stays Live, as it may fill after all.
            let unresolved = millis(self.desk.timing.unresolved);
            let outlives = |&i: &usize| {
                let leg = &trade.legs[i];
                let since = leg.cancel_answered_ms.unwrap_or(u64::MAX);
                let read = leg.unread_since_ms.is_none();
                read && leg.state == LegState::Live
                    && clock_ms().saturating_sub(since) >= unresolved
            };
            if answered.iter().any(outlives) {
                self.report_unresolved(trade);
            }
        }
        if gone {
            // Written before the orders that protected it are cancelled.
            self.save(trade);
        }

        if trade.remaining > Decimal::ZERO {
            if trade.phase == TradePhase::Closing && !trade.is_mixed() {
                return self.close(trade, &symbol).await;
            }
            let (stop, grace) = (trade.stop_loss, self.desk.timing.stop_grace);
            let mut listed = self.cover(trade, &symbol, stop, grace).await?;
            if listed.is_none() {
                // A stop that triggered after the positions were read is not
                // missing, but what it left needs one now. An unreadable list
                // does not hold up the close.
                let before = trade.remaining;
                let seen = self.observe(trade, &symbol).await;
                if seen.is_ok() && trade.remaining.is_zero() {
                    return Ok(false);
                }
                if seen.is_ok() && trade.remaining < before {
                    fresh &= seen.is_ok_and(|fresh| fresh);
                    listed = self.cover(trade, &symbol, stop, Duration::ZERO).await?;
                }
            }
            let Some(listed) = listed else {
                trade.phase = TradePhase::Closing;
                trade.issue = Some(TradeIssue::StopMissing);
                self.save(trade);
                self.auto_disable(&trade.strategy_id, AutoDisable::StopFailed);
                // First, so nothing fills behind the close.
                self.cancel_entries(trade).await?;
                if !trade.is_mixed() {
                    return self.close(trade, &symbol).await;
                }
                return Ok(false);
            };
            trade.stop_confirmed_at_ms = Some(started);
            let tidy = self.cancel_old_stops(trade, &listed).await;
            if fresh && !trade.is_mixed() {
                self.follow_tp1(trade, &listed).await?;
            }
            self.move_stop(trade, &symbol).await?;
            if !fresh {
                return Err(ENTRY_UNREADABLE);
            }
            if trade.is_mixed() {
                return Ok(false);
            }
            self.place_take_profits(trade, &symbol, &listed).await?;
            // A pass that still saw, or just made, an old stop needs another.
            return Ok(tidy
                && trade.stop_loss == stop
                && !trade.in_motion()
                && !trade.exit_pending()
                && !(trade.cancel_entries && trade.has_pending())
                && trade.remaining >= trade.own_qty);
        }
        if !fresh {
            return Err(ENTRY_UNREADABLE);
        }
        if trade.has_pending() || trade.own_qty > Decimal::ZERO {
            return Ok(!trade.in_motion() && trade.own_qty.is_zero() && !cancel);
        }
        self.finish(trade, &symbol).await
    }

    /// Read positions, then entry orders, and update the trade. In this
    /// order the orders are never older than the positions, so a position
    /// larger than the fills is not a fill that was read too late. False
    /// when an entry order could not be read: the position is then still
    /// taken over and protected, up to what that order may have filled.
    async fn observe(&self, trade: &mut CopiedTrade, symbol: &Symbol) -> Result<bool, WeexError> {
        let started = clock_ms();
        let positions = self.client.positions().await?;
        let position = OnSymbol::find(trade, &positions);
        let held = position.count > 0;
        let mut fresh = self.refresh_legs(trade, symbol, held, false).await;
        if trade
            .position_id
            .is_some_and(|id| position.count == 1 && id != position.id)
        {
            self.adopt(trade, symbol).await;
        }
        if position.size > most(trade, fresh) && !trade.foreign {
            // An order reported as final may have filled more after all.
            fresh &= self.refresh_legs(trade, symbol, held, true).await;
        }
        let confirm = millis(self.desk.timing.confirm);
        let most = most(trade, fresh);
        observe_position(trade, &position, most, clock_ms(), confirm);
        if fresh {
            trade.read_since_start = true;
            trade.read_at_ms = Some(started);
        }
        Ok(fresh)
    }

    /// The position has another id than before: the earlier one is closed and
    /// took its quantity with it. Only later fills can be in the new one, and
    /// only what the exits do not account for.
    async fn adopt(&self, trade: &mut CopiedTrade, symbol: &Symbol) {
        let mut own = trade.own_qty - trade.held_qty;
        match self.exits(trade, symbol).await {
            Ok((exited, _)) => own = own.min(trade.filled() - exited),
            Err(error) => tracing::warn!(%error, "exits of the earlier position not readable"),
        }
        trade.own_qty = own.max(Decimal::ZERO);
        trade.held_qty = Decimal::ZERO;
        trade.count_gone();
        trade.protected_qty = Decimal::ZERO;
        trade.position_id = None;
    }

    /// Update every order that can still change: by order id, else by
    /// client order id in the open orders and the history. One that stays
    /// unreadable for [`Timing::unresolved`] stops the strategy; without an
    /// order id and without a position (`held`) it is then cancelled by name
    /// and written off once nothing shows it exists. With a position it stays
    /// unknown: the position is protected and needs the owner. `recheck` also
    /// reads final orders that did not fill completely. True when every
    /// order was read or settled.
    async fn refresh_legs(
        &self,
        trade: &mut CopiedTrade,
        symbol: &Symbol,
        held: bool,
        recheck: bool,
    ) -> bool {
        let unresolved = millis(self.desk.timing.unresolved);
        let before = trade.filled();
        // Read once, and only when an id lookup is not enough.
        let mut listed: Option<Result<Listed, WeexError>> = None;
        let (mut fresh, mut overdue) = (true, false);
        let entries = trade.legs.len();
        for i in 0..entries + trade.exits.len() {
            let leg = leg_at(trade, i);
            let active = matches!(leg.state, LegState::Sent | LegState::Live);
            let doubtful = leg.state == LegState::Done && leg.filled < leg.quantity;
            if !active && !(recheck && doubtful) {
                continue;
            }
            let mut order = None;
            if let Some(id) = leg.order_id {
                match self.client.order(id).await {
                    Ok(found) => order = Some(found),
                    Err(error) => tracing::warn!(%error, "order not readable by id"),
                }
            }
            let unclear = order.as_ref().is_none_or(|order| {
                matches!(order.status, OrderStatus::Other | OrderStatus::Canceling)
            });
            if unclear && listed.is_none() {
                listed = Some(self.list_orders(trade, symbol).await);
            }
            let leg = leg_at(trade, i);
            let mut ended = false;
            if let (true, Some(Ok(listed))) = (unclear, &listed) {
                order = order.or_else(|| listed.find(leg).cloned());
                ended = listed.ended(leg);
            }
            let now = clock_ms();
            if order.is_some_and(|order| leg.update(&order, ended, now)) {
                leg.unread_since_ms = None;
                // An immediate order cannot still be working by then.
                overdue |= leg.immediate
                    && leg.state == LegState::Live
                    && now.saturating_sub(leg.sent_at_ms) >= unresolved;
                continue;
            }
            let since = *leg.unread_since_ms.get_or_insert(now);
            let late = now.saturating_sub(since) >= unresolved;
            overdue |= late;
            if leg.state != LegState::Sent || !matches!(listed, Some(Ok(_))) {
                fresh = false;
            } else if late && i >= entries {
                // A lost partial close cannot rest, so there is nothing to
                // cancel; an open position says nothing about it.
                leg.state = LegState::NotPlaced;
            } else if late && !held && self.never_arrived(trade, symbol, i).await {
                trade.legs[i].state = LegState::NotPlaced;
            }
        }
        trade.add_fills(before, clock_ms());
        trade.take_off_exits();
        if overdue {
            self.report_unresolved(trade);
        }
        fresh
    }

    fn report_unresolved(&self, trade: &mut CopiedTrade) {
        trade.issue = Some(TradeIssue::OrderUnresolved);
        self.auto_disable(&trade.strategy_id, AutoDisable::OrderUnresolved);
    }

    /// A last attempt to cancel an entry that was never found, by its client
    /// order id. True when it is still in no list after that and no open
    /// entry order on the symbol could be it under another name. The answer
    /// to the cancel says nothing: WEEX has no clear one for unknown orders.
    async fn never_arrived(&self, trade: &CopiedTrade, symbol: &Symbol, i: usize) -> bool {
        let leg = &trade.legs[i];
        let Ok(id) = ClientOrderId::new(&leg.client_order_id) else {
            return false;
        };
        let cancel = CancelTarget::ClientOrderId(id);
        if let Err(error) = self.client.cancel_order(&cancel).await {
            tracing::warn!(%error, "lost entry cancel not confirmed");
        }
        let Ok(listed) = self.list_orders(trade, symbol).await else {
            return false;
        };
        let unattributed = listed.open.iter().any(|order| {
            order.position_side == trade.side
                && order.side != trade.exit_side()
                && !order.reduce_only
                && !trade
                    .legs
                    .iter()
                    .any(|leg| leg.order_id == Some(order.order_id))
        });
        listed.find(leg).is_none() && !unattributed
    }

    /// Open orders first, then the history: an order that finishes in
    /// between is then in the history.
    async fn list_orders(&self, trade: &CopiedTrade, symbol: &Symbol) -> Result<Listed, WeexError> {
        let mut open = Vec::new();
        for page in 0..MAX_PAGES {
            let batch = self.client.open_orders(Some(symbol), page).await?;
            let last = batch.len() < 100;
            open.extend(batch);
            if last {
                let history = self.history(trade, symbol).await?;
                return Ok(Listed { open, history });
            }
        }
        Err(WeexError::TooLarge)
    }

    /// Orders of the symbol since the trade opened.
    async fn history(&self, trade: &CopiedTrade, symbol: &Symbol) -> Result<Vec<Order>, WeexError> {
        let end = clock_ms().saturating_add(MAX_SKEW_MS);
        let start = trade
            .opened_at_ms
            .saturating_sub(MAX_SKEW_MS)
            .max(end.saturating_sub(MAX_HISTORY_MS));
        let mut orders = Vec::new();
        for page in 0..MAX_PAGES {
            let batch = self
                .client
                .order_history(Some(symbol), Some(start), Some(end), page)
                .await?;
            let last = batch.len() < 100;
            orders.extend(batch);
            if last {
                return Ok(orders);
            }
        }
        Err(WeexError::TooLarge)
    }

    async fn exits(
        &self,
        trade: &CopiedTrade,
        symbol: &Symbol,
    ) -> Result<(Decimal, Decimal), WeexError> {
        match self.history(trade, symbol).await {
            Ok(orders) => Ok(trade.realized(&orders)),
            // More orders than are read: as good as not found. The trade then
            // ends once its position stays away.
            Err(WeexError::TooLarge) => Ok((Decimal::ZERO, Decimal::ZERO)),
            Err(error) => Err(error),
        }
    }

    /// Cancel every entry order that can still fill. A failed cancel shows
    /// when the order is read next, and is then repeated. At a rate limit it
    /// stops and returns the wait: more calls would only prolong it.
    async fn cancel_entries(&self, trade: &CopiedTrade) -> Result<Cancels, WeexError> {
        let mut cancels = Cancels::default();
        for (i, leg) in trade.legs.iter().enumerate() {
            let target = match (leg.state, leg.order_id) {
                (LegState::Live, Some(id)) => CancelTarget::OrderId(id),
                (LegState::Sent, _) => {
                    CancelTarget::ClientOrderId(ClientOrderId::new(&leg.client_order_id)?)
                }
                _ => continue,
            };
            let sent = self.client.cancel_order(&target).await;
            if sent.as_ref().err().is_none_or(WeexError::is_answer) {
                cancels.answered.push(i);
            }
            if let Err(error) = sent {
                tracing::warn!(%error, "entry cancel not confirmed");
                if let WeexError::RateLimited { retry_after_secs } = error {
                    let wait = Duration::from_secs(retry_after_secs.unwrap_or(1).max(1));
                    cancels.limited = Some(wait.min(MAX_CANCEL_PAUSE));
                    break;
                }
            }
        }
        Ok(cancels)
    }

    // ---- protection ----

    async fn algo_orders(&self, trade: &CopiedTrade) -> Result<Vec<AlgoOrder>, WeexError> {
        let symbol = Symbol::new(&trade.symbol)?;
        let mut orders = Vec::new();
        for page in 1..=MAX_PAGES {
            let batch = self.client.open_algo_orders(Some(&symbol), page).await?;
            let last = batch.len() < 100;
            orders.extend(batch.into_iter().filter(|order| is_own(trade, order)));
            if last {
                return Ok(orders);
            }
        }
        Err(WeexError::TooLarge)
    }

    /// Make sure stop-loss orders at `trigger` for the whole position are
    /// listed on the exchange. Missing quantity gets a stop of its own after
    /// `grace`, the time the stop attached to the entry may need to appear.
    /// Returns the trade's conditional orders, or `None` when the position is
    /// still not covered after that. A rate limit is waited out a few times.
    async fn cover(
        &self,
        trade: &mut CopiedTrade,
        symbol: &Symbol,
        trigger: Decimal,
        grace: Duration,
    ) -> Result<Option<Vec<AlgoOrder>>, WeexError> {
        let timing = self.desk.timing;
        let current = trigger == trade.stop_loss;
        let started = Instant::now();
        let mut placed: Option<Instant> = None;
        let mut late_before = trade.late_stop;
        let mut waits = 0..MAX_RATE_WAITS;
        loop {
            let listed = match self.algo_orders(trade).await {
                Ok(listed) => listed,
                // Seen covered before and only the read fails now: retry in
                // the next pass instead of closing a protected position.
                Err(error) if trade.protected_qty >= trade.remaining => return Err(error),
                Err(error) => {
                    tracing::warn!(%error, "stop-loss orders not readable");
                    if let Some(wait) = rate_wait(&error).filter(|_| waits.next().is_some()) {
                        tokio::time::sleep(wait.max(timing.poll)).await;
                        continue;
                    }
                    Vec::new()
                }
            };
            if placed.is_some() {
                let sent = stop_id(trade, trade.stop_attempts);
                if listed.iter().any(|o| o.client_algo_id == sent.as_str()) {
                    trade.late_stop = late_before;
                }
            }
            let covered = covered(trade, &listed, trigger);
            if current {
                trade.protected_qty = covered;
            }
            if covered >= trade.remaining {
                return Ok(Some(listed));
            }
            match placed {
                None if started.elapsed() >= grace => {
                    trade.stop_attempts += 1;
                    // Until it is seen, whatever stops us from looking.
                    late_before = trade.late_stop;
                    trade.late_stop = true;
                    self.save(trade);
                    let request = TpSlRequest {
                        symbol: symbol.clone(),
                        client_algo_id: stop_id(trade, trade.stop_attempts),
                        plan_type: PlanType::StopLoss,
                        trigger_price: trigger,
                        execute_price: None,
                        quantity: Some(trade.remaining - covered),
                        position_side: trade.side,
                        trigger_price_type: Some(WorkingType::ContractPrice),
                    };
                    if let Err(error) = self.client.place_tp_sl(&request).await {
                        tracing::error!(%error, "stop-loss order not confirmed");
                        if error.definitely_not_executed() {
                            trade.late_stop = late_before;
                        }
                        if let Some(wait) = rate_wait(&error).filter(|_| waits.next().is_some()) {
                            tokio::time::sleep(wait.max(timing.poll)).await;
                            continue;
                        }
                        if error.definitely_not_executed() {
                            return Ok(None);
                        }
                    }
                    placed = Some(Instant::now());
                }
                Some(at) if at.elapsed() >= timing.confirm => return Ok(None),
                _ => tokio::time::sleep(timing.poll).await,
            }
        }
    }

    /// Put a stop at `new_stop` next to the current one, and switch once it
    /// covers the position. If that fails the current one simply stays.
    /// ponytail: always a new order, never `modifyTpSlOrder`: whether WEEX
    /// amends a stop without a gap is not documented.
    async fn move_stop(&self, trade: &mut CopiedTrade, symbol: &Symbol) -> Result<(), WeexError> {
        let Some(target) = trade.new_stop else {
            return Ok(());
        };
        if target != trade.stop_loss {
            let covered = self.cover(trade, symbol, target, Duration::ZERO).await?;
            trade.old_stops.retain(|stop| *stop != target);
            let leftover = if covered.is_some() {
                if trade.issue == Some(TradeIssue::StopMoveFailed) {
                    trade.issue = None;
                }
                std::mem::replace(&mut trade.stop_loss, target)
            } else {
                trade.issue = Some(TradeIssue::StopMoveFailed);
                target
            };
            trade.old_stops.push(leftover);
        }
        trade.new_stop = None;
        // Written before a later pass cancels the old stop.
        self.save(trade);
        Ok(())
    }

    /// Cancel stops at other triggers than the current one, which was just
    /// seen to cover the position. True when there were none.
    async fn cancel_old_stops(&self, trade: &CopiedTrade, listed: &[AlgoOrder]) -> bool {
        let mut none = true;
        for order in listed {
            let old = order.trigger_price.is_some_and(|trigger| {
                trigger != trade.stop_loss && trade.old_stops.contains(&trigger)
            });
            if old && order.trigger_price != trade.new_stop {
                none = false;
                if let Err(error) = self.client.cancel_algo_order(order.algo_id).await {
                    tracing::warn!(%error, "old stop-loss cancel not confirmed");
                }
            }
        }
        none
    }

    /// Once a take-profit was reached: no more entries, and the stop goes to
    /// the entry. Tried again while the price is on the wrong side of the
    /// entry, and [`MAX_TP1_MOVES`] times when the move itself fails; the
    /// issue of the last failure then stays. A follow-up that says the same
    /// does nothing twice: a stop at the entry or better is left alone,
    /// whoever moved it.
    async fn follow_tp1(
        &self,
        trade: &mut CopiedTrade,
        listed: &[AlgoOrder],
    ) -> Result<(), WeexError> {
        if !trade.strategy.tp1_moves_sl_to_entry || trade.phase != TradePhase::Open {
            return Ok(());
        }
        if trade.tp1 == Tp1::Waiting && trade.take_profit_hit(listed) {
            trade.tp1 = Tp1::Hit;
            trade.cancel_entries = true;
        }
        // Also not while a move is under way.
        if trade.tp1 != Tp1::Hit || trade.new_stop.is_some() {
            return Ok(());
        }
        let Ok((plan, _)) = self.plan(trade, &[Action::Tp1Hit]).await else {
            return Err(WeexError::InvalidInput("no price for the stop at entry"));
        };
        let target = plan.steps.iter().find_map(|step| match step {
            ManagementStep::MoveSl { stop_loss, .. } => Some(*stop_loss),
            _ => None,
        });
        match target {
            Some(stop) if trade.tp1_moves < MAX_TP1_MOVES => {
                trade.tp1_moves += 1;
                move_stop_to(trade, stop);
            }
            None if !plan.skipped.is_empty() => {}
            _ => trade.tp1 = Tp1::Handled,
        }
        Ok(())
    }

    /// Place take-profits for quantity that filled since the last time, once
    /// no entry order is half filled. Each is sent once. ponytail: a refused
    /// one is reported, not retried; the stop-loss covers the position. So is
    /// one whose sending was cut short by a crash.
    async fn place_take_profits(
        &self,
        trade: &mut CopiedTrade,
        symbol: &Symbol,
        listed: &[AlgoOrder],
    ) -> Result<(), WeexError> {
        for tp in &mut trade.take_profits {
            if tp.sent && !tp.confirmed {
                tp.confirmed = listed
                    .iter()
                    .any(|order| order.client_algo_id == tp.client_algo_id);
                if !tp.confirmed {
                    trade.issue.get_or_insert(TradeIssue::TakeProfitMissing);
                }
            }
        }
        let filling = trade
            .legs
            .iter()
            .any(|leg| leg.state == LegState::Live && leg.filled > Decimal::ZERO);
        let new = (trade.filled() - trade.tp_planned_qty).min(trade.remaining);
        if new > Decimal::ZERO && !filling && !trade.tps.is_empty() {
            let Ok(rules) = self.rules(symbol).await else {
                return Err(WeexError::InvalidInput("no symbol rules"));
            };
            let key = format!("{}/{}", trade.key(), trade.take_profits.len());
            let orders =
                take_profit_orders(&trade.strategy, &rules, trade.side, &trade.tps, new, &key);
            trade.tp_planned_qty = trade.filled();
            trade
                .take_profits
                .extend(orders.into_iter().filter_map(|order| {
                    Some(TakeProfit {
                        client_algo_id: order.client_algo_id.to_string(),
                        trigger_price: order.trigger_price,
                        quantity: order.quantity?,
                        sent: false,
                        confirmed: false,
                    })
                }));
        }
        for i in 0..trade.take_profits.len() {
            if trade.take_profits[i].sent || self.desk.halted.is_up() {
                continue;
            }
            trade.take_profits[i].sent = true;
            let saved = self.save(trade);
            if !saved || self.desk.halted.is_up() {
                // Placed by a pass after the halt.
                trade.take_profits[i].sent = false;
                return Ok(());
            }
            let tp = &trade.take_profits[i];
            let request = TpSlRequest {
                symbol: symbol.clone(),
                client_algo_id: ClientOrderId::new(&tp.client_algo_id)?,
                plan_type: PlanType::TakeProfit,
                trigger_price: tp.trigger_price,
                execute_price: None,
                quantity: Some(tp.quantity),
                position_side: trade.side,
                trigger_price_type: Some(WorkingType::ContractPrice),
            };
            match self.client.place_tp_sl(&request).await {
                Ok(_) => trade.take_profits[i].confirmed = true,
                Err(error) => {
                    tracing::warn!(%error, "take-profit order not confirmed");
                    trade.issue = Some(TradeIssue::TakeProfitMissing);
                }
            }
        }
        Ok(())
    }

    // ---- close ----

    /// What already left the position by its exits is not ours any more.
    /// False when the position holds more than can then still be ours;
    /// `fresh` as for [`most`].
    async fn cap_at_exits(
        &self,
        trade: &mut CopiedTrade,
        symbol: &Symbol,
        fresh: bool,
    ) -> Result<bool, WeexError> {
        let (exited, _) = trade.realized(&self.history(trade, symbol).await?);
        let left = (trade.filled() - exited).max(Decimal::ZERO);
        trade.own_qty = trade.own_qty.min(left);
        Ok(most(trade, fresh) >= trade.remaining)
    }

    /// A stop that was never listed may appear after its trade was closed,
    /// and then act on a later position. Look once more when enough time has
    /// passed. Only stops named by the broker: anything else can belong to
    /// the owner or to a newer trade by now.
    async fn cancel_late_stops(&self) -> Result<(), WeexError> {
        let gone = millis(self.desk.timing.gone);
        let late = |trade: &&CopiedTrade| {
            let waited = |at| clock_ms().saturating_sub(at) >= gone;
            trade.late_stop && trade.closed_at_ms.is_some_and(waited)
        };
        let ledger = self.desk.ledger().ledger().trades.clone();
        for trade in ledger.iter().filter(late) {
            let mut left = false;
            for order in self.algo_orders(trade).await? {
                if is_placed_stop(trade, &order) {
                    // Looked for again in the next pass.
                    left = true;
                    self.client.cancel_algo_order(order.algo_id).await?;
                }
            }
            if !left {
                let mut trade = trade.clone();
                trade.late_stop = false;
                self.save(&trade);
            }
        }
        Ok(())
    }

    /// Close the position by symbol and position id and wait until it is no
    /// longer listed. Its stop-loss stays until then. Repeating this after an
    /// unknown outcome is safe: it names one position and can only close it.
    /// What already left the position by its exits is not ours any more: if
    /// it is still as large, the owner added to it, and nothing is closed.
    ///
    /// Deliberate exception to "never closes the owner's quantity": when the
    /// exits cannot be read, the close goes on with the quantity in the
    /// ledger. A flatten must not wait for a history that stays unreadable,
    /// and only an unseen exit plus a purchase of the owner that hides it
    /// would make it close too much.
    async fn close(&self, trade: &mut CopiedTrade, symbol: &Symbol) -> Result<bool, WeexError> {
        let Some(position_id) = trade.position_id else {
            return Ok(false);
        };
        match self.cap_at_exits(trade, symbol, false).await {
            Ok(true) => {}
            // The next pass compares it with a new position list.
            Ok(false) => return Ok(false),
            Err(error) => tracing::warn!(%error, "exits not readable before a close"),
        }
        trade.close_attempts += 1;
        self.save(trade);
        if let Err(error) = self.client.close_position(symbol, position_id).await {
            tracing::warn!(%error, "position close not confirmed");
        }
        let started = Instant::now();
        loop {
            let positions = self.client.positions().await;
            let closed = positions.as_ref().is_ok_and(|list| {
                !list
                    .iter()
                    .any(|p| p.id == position_id && !p.size.is_zero())
            });
            if closed {
                // The next pass finds the exits and cleans up.
                trade.remaining = Decimal::ZERO;
                trade.absent_since_ms = Some(clock_ms());
                return Ok(false);
            }
            if started.elapsed() >= self.desk.timing.confirm {
                if trade.close_attempts >= MAX_CLOSE_ATTEMPTS {
                    trade.issue = Some(TradeIssue::CloseFailed);
                    self.auto_disable(&trade.strategy_id, AutoDisable::CloseFailed);
                }
                return positions.map(|_| false);
            }
            tokio::time::sleep(self.desk.timing.poll).await;
        }
    }

    /// Nothing is open any more: cancel the conditional orders left behind,
    /// so they cannot act on a later trade, and book the result. Whatever led
    /// here, no conditional order goes while the symbol holds a position on
    /// this side: it may be ours after all, and those orders its only stop.
    /// A late order report and a late position list can agree, so the entry
    /// orders must have been final for [`Timing::confirm`] and are then read
    /// once more, before the positions.
    async fn finish(&self, trade: &mut CopiedTrade, symbol: &Symbol) -> Result<bool, WeexError> {
        let now = clock_ms();
        let confirm = millis(self.desk.timing.confirm);
        let done = |leg: &&mut Leg| leg.state == LegState::Done;
        let last = trade.legs.iter_mut().filter(done);
        let last = last.map(|leg| *leg.final_since_ms.get_or_insert(now)).max();
        if last.is_some_and(|since| now.saturating_sub(since) < confirm) {
            return Ok(false);
        }
        if !self.refresh_legs(trade, symbol, false, true).await {
            return Err(ENTRY_UNREADABLE);
        }
        if trade.has_pending() || trade.own_qty > Decimal::ZERO {
            return Ok(false);
        }
        if OnSymbol::find(trade, &self.client.positions().await?).count > 0 {
            if trade.foreign {
                self.auto_disable(&trade.strategy_id, AutoDisable::OrderUnresolved);
            }
            return Ok(false);
        }
        for order in self.algo_orders(trade).await? {
            if let Err(error) = self.client.cancel_algo_order(order.algo_id).await {
                tracing::warn!(%error, "conditional cancel not confirmed");
            }
        }
        if !self.algo_orders(trade).await?.is_empty() {
            return Ok(false);
        }
        let filled = trade.filled();
        let (exited, pnl) = if filled > Decimal::ZERO {
            self.exits(trade, symbol).await?
        } else {
            (Decimal::ZERO, Decimal::ZERO)
        };
        // A position whose entry order was never found has no known result.
        let unexplained = filled.is_zero() && trade.position_id.is_some();
        trade.realized_pnl = Some(if exited >= filled && !unexplained {
            pnl
        } else {
            // An order written off without an answer matters more.
            let mut orders = trade.legs.iter().chain(&trade.exits);
            let lost =
                orders.any(|leg| leg.state == LegState::NotPlaced && leg.unread_since_ms.is_some());
            trade.issue = Some(if lost {
                TradeIssue::OrderUnresolved
            } else {
                TradeIssue::PnlEstimated
            });
            pnl.min(-trade.risk)
        });
        trade.new_stop = None;
        trade.phase = TradePhase::Closed;
        trade.closed_at_ms = Some(clock_ms());
        Ok(true)
    }
}

/// Entries first, then partial closes.
fn leg_at(trade: &mut CopiedTrade, i: usize) -> &mut Leg {
    match i.checked_sub(trade.legs.len()) {
        None => &mut trade.legs[i],
        Some(exit) => &mut trade.exits[exit],
    }
}

/// Aim for `stop`, unless a move to an even tighter one is still under way.
fn move_stop_to(trade: &mut CopiedTrade, stop: Decimal) {
    trade.new_stop = Some(match (trade.new_stop, trade.side) {
        (None, _) => stop,
        (Some(other), PositionSide::Long) => other.max(stop),
        (Some(other), PositionSide::Short) => other.min(stop),
    });
}

fn is_tighter(trade: &CopiedTrade, stop: Decimal) -> bool {
    match trade.side {
        PositionSide::Long => stop > trade.stop_loss,
        PositionSide::Short => stop < trade.stop_loss,
    }
}

/// Whether the stop is on the losing side of every entry order.
fn is_before_entries(trade: &CopiedTrade, stop: Decimal) -> bool {
    trade.legs.iter().all(|leg| match trade.side {
        PositionSide::Long => stop < leg.price,
        PositionSide::Short => stop > leg.price,
    })
}

fn drop_planned(trade: &mut CopiedTrade) {
    for leg in &mut trade.legs {
        if leg.state == LegState::Planned {
            leg.state = LegState::NotPlaced;
        }
    }
}

/// What came of cancelling a trade's entries.
#[derive(Default)]
struct Cancels {
    /// Entries whose cancel WEEX answered, accepted or not.
    answered: Vec<usize>,
    /// How long WEEX wants us to wait.
    limited: Option<Duration>,
}

/// Orders of the symbol since the trade opened.
struct Listed {
    open: Vec<Order>,
    history: Vec<Order>,
}

impl Listed {
    fn is(leg: &Leg, order: &Order) -> bool {
        leg.order_id == Some(order.order_id) || order.client_order_id == leg.client_order_id
    }

    fn find(&self, leg: &Leg) -> Option<&Order> {
        let mut all = self.history.iter().chain(&self.open);
        all.find(|order| Self::is(leg, order))
    }

    /// It is in the history and no longer open. A working status there says
    /// that the open orders are behind.
    fn ended(&self, leg: &Leg) -> bool {
        let finished = |order: &Order| Self::is(leg, order) && !order.status.is_working();
        self.history.iter().any(finished) && !self.open.iter().any(|order| Self::is(leg, order))
    }
}

/// What the account holds on the trade's symbol and side. Combined mode has
/// one position per side; with more they cannot be told apart.
#[derive(Default)]
struct OnSymbol {
    count: usize,
    id: u64,
    size: Decimal,
}

impl OnSymbol {
    fn find(trade: &CopiedTrade, positions: &[Position]) -> Self {
        positions
            .iter()
            .filter(|p| p.symbol == trade.symbol && p.side == trade.side && p.size > Decimal::ZERO)
            .fold(Self::default(), |sum, p| Self {
                count: sum.count + 1,
                id: p.id,
                size: sum.size.saturating_add(p.size),
            })
    }
}

/// The largest position our orders can explain. Without a `fresh` reading an
/// order may have filled more than it says.
fn most(trade: &CopiedTrade, fresh: bool) -> Decimal {
    let mut most = trade.own_qty + trade.pending(LegState::Sent);
    if !fresh {
        most += trade.pending(LegState::Live);
    }
    most
}

/// Update position id, open quantity and the excess marks. The symbol had no
/// position when the trade opened, so a same-side position of at most `most`
/// is ours. A larger one also holds someone else's quantity. A position that
/// shrank cannot grow again without a new fill of ours.
fn observe_position(
    trade: &mut CopiedTrade,
    position: &OnSymbol,
    most: Decimal,
    now: u64,
    confirm_ms: u64,
) {
    trade.remaining = most.min(position.size);
    if position.count == 0 {
        trade.excess_since_ms = None;
        if trade.own_qty > Decimal::ZERO {
            trade.absent_since_ms.get_or_insert(now);
        }
        return;
    }
    trade.absent_since_ms = None;
    if position.size > most || position.count > 1 {
        let since = *trade.excess_since_ms.get_or_insert(now);
        // Not on the first read: an order report may lag behind.
        if now.saturating_sub(since) >= confirm_ms {
            trade.foreign = true;
            trade.issue = Some(TradeIssue::ForeignQuantity);
        }
    } else {
        trade.excess_since_ms = None;
    }
    if position.count == 1 && trade.remaining > Decimal::ZERO {
        trade.position_id = Some(position.id);
        trade.held_qty = trade.remaining;
    }
    if position.size >= trade.own_qty {
        trade.fill_since_ms = None;
    } else if trade
        .fill_since_ms
        .is_none_or(|since| now.saturating_sub(since) >= confirm_ms)
    {
        // Smaller, and not because a fill still has to show up.
        trade.own_qty = position.size;
        trade.fill_since_ms = None;
    }
}

/// How long WEEX wants us to wait, when that is why a call was refused.
fn rate_wait(error: &WeexError) -> Option<Duration> {
    match error {
        WeexError::RateLimited { retry_after_secs } => {
            let wait = Duration::from_secs(retry_after_secs.unwrap_or(1));
            Some(wait.min(MAX_RATE_WAIT))
        }
        _ => None,
    }
}

/// A conditional order of this trade: named by the broker, or attached.
fn is_own(trade: &CopiedTrade, order: &AlgoOrder) -> bool {
    order.symbol == trade.symbol
        && order.position_side == trade.side
        && order.side == trade.exit_side()
        && (is_placed_stop(trade, order)
            || is_attached_stop(trade, order)
            || trade
                .take_profits
                .iter()
                .any(|tp| tp.client_algo_id == order.client_algo_id))
}

/// A stop the broker placed itself, for quantity that had filled.
fn is_placed_stop(trade: &CopiedTrade, order: &AlgoOrder) -> bool {
    (1..=trade.stop_attempts).any(|n| stop_id(trade, n).as_str() == order.client_algo_id)
}

fn stop_id(trade: &CopiedTrade, attempt: u32) -> ClientOrderId {
    client_order_id(&trade.key(), &format!("stop{attempt}"))
}

/// The stop WEEX made from an entry order: it has no name of ours, but it is
/// a stop on the closing side at one of the trade's exact trigger prices.
fn is_attached_stop(trade: &CopiedTrade, order: &AlgoOrder) -> bool {
    let kind = order.order_type.to_ascii_uppercase();
    order.trigger_price.is_some_and(|trigger| {
        trigger == trade.stop_loss
            || trade.new_stop == Some(trigger)
            || trade.old_stops.contains(&trigger)
    }) && kind.contains("STOP")
        && !kind.contains("PROFIT")
        && !is_placed_stop(trade, order)
}

/// Quantity covered by stop-loss orders waiting for `trigger`.
/// Anything unclear counts as not covered; `Unactivated` too, as it may
/// belong to an entry that has not filled. An attached stop may be listed
/// before its entry fills, so unfilled entry quantity, also of cancelled
/// orders, is taken off what the attached ones cover. ponytail: that can
/// leave an attached stop next to one of ours for the same quantity. Both only
/// reduce, but in a position that also holds the owner's quantity the surplus
/// one can sell some of that; cancel it there if this ever happens.
fn covered(trade: &CopiedTrade, orders: &[AlgoOrder], trigger: Decimal) -> Decimal {
    let (mut placed, mut attached) = (Decimal::ZERO, Decimal::ZERO);
    for order in orders {
        let waiting = matches!(
            order.algo_status,
            OrderStatus::New | OrderStatus::Pending | OrderStatus::Untriggered
        );
        let sum = if !waiting || order.trigger_price != Some(trigger) {
            continue;
        } else if is_placed_stop(trade, order) {
            &mut placed
        } else if is_attached_stop(trade, order) {
            &mut attached
        } else {
            continue;
        };
        *sum = sum.saturating_add(if order.close_position {
            trade.remaining
        } else {
            order.quantity.unwrap_or_default()
        });
    }
    let unfilled: Decimal = trade
        .legs
        .iter()
        .filter(|leg| leg.state != LegState::NotPlaced)
        .map(|leg| leg.quantity - leg.filled)
        .sum();
    placed.saturating_add((attached - unfilled).max(Decimal::ZERO))
}

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;
