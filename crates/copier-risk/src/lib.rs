//! Pure decision core of the WEEX signal-copier broker.
//!
//! Given the owner-signed mandate, a ledger snapshot, a parsed signal and a
//! market snapshot, [`evaluate_entry`] either rejects with a closed reason
//! code or returns the exact WEEX orders to send. [`evaluate_followup`] turns
//! follow-up actions into position-management steps that never add risk, and
//! [`flatten`] closes copied positions one by one by position id.
//!
//! Nothing here does I/O, reads a clock or verifies signatures: the broker
//! verifies the mandate signature, reads the exchange and passes the current
//! time in. Money, prices and quantities are [`Decimal`], never floats.
//! Percentages are written as percent (`1` = 1 %), basis points as `u32`.

use jarvis_weex::Symbol;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

mod entry;
mod manage;
#[cfg(test)]
mod tests;

pub use entry::{evaluate_entry, take_profit_orders, EntryPlan, MAX_CLOCK_SKEW_MS};
pub use manage::{evaluate_followup, flatten, Followup, FollowupPlan, ManagementStep};

/// Largest mandate JSON accepted by [`Mandate::from_json`].
pub const MAX_MANDATE_BYTES: usize = 16 * 1024;
/// Most instruments one mandate may allow.
pub const MAX_INSTRUMENTS: usize = 50;
/// Most take-profit levels a signal carries (TP1 to TP5).
pub const MAX_TP_LEVELS: usize = 5;

/// Venue environment a mandate is signed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Environment {
    Simulation,
    Production,
}

impl Environment {
    fn is(self, venue: jarvis_weex::Environment) -> bool {
        matches!(
            (self, venue),
            (Self::Simulation, jarvis_weex::Environment::Simulation)
                | (Self::Production, jarvis_weex::Environment::Production)
        )
    }
}

/// The owner-signed limits of one copier strategy. The broker verifies the
/// signature before it uses a mandate; this crate validates the values and
/// enforces them. Validation bounds are sanity ceilings that catch typos
/// (`100` for `1`); they never raise a limit the owner signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mandate {
    pub environment: Environment,
    /// Unix milliseconds. The mandate is void from this instant on.
    pub expires_at_ms: u64,
    /// WEEX symbols this mandate may trade, such as `BTCUSDT`.
    pub instruments: Vec<String>,
    /// Worst-case loss of one signal, fees and stop slippage included, as a
    /// percentage of equity. At most 5.
    pub risk_per_trade_pct: Decimal,
    /// Today's realised loss plus all open risk plus a new signal's risk may
    /// not exceed this. At least `risk_per_trade_pct`, at most 20.
    pub daily_loss_pct: Decimal,
    /// Reaching it disables the mandate until a new one is signed. At least
    /// `daily_loss_pct`, at most 50.
    pub weekly_loss_pct: Decimal,
    /// Copied trades open or pending at once, over all channels (1-20). A
    /// channel never holds more than one trade per instrument.
    pub max_open_positions: u32,
    /// Accepted signals per day (1-100).
    pub max_trades_per_day: u32,
    /// Isolated leverage cap (1-20); the symbol maximum applies if lower.
    pub max_leverage: u32,
    /// Allowed stop-loss distance from every entry and from the live price.
    pub sl_min_distance_pct: Decimal,
    /// Above `sl_min_distance_pct`, at most 50.
    pub sl_max_distance_pct: Decimal,
    /// Largest take-profit distance from the live price (at most 100). It
    /// catches levels that a decimal or thousands separator mix-up scaled.
    pub tp_max_distance_pct: Decimal,
    /// Oldest signal still acted on (1 ms to 10 minutes).
    pub max_signal_age_ms: u64,
    /// Largest distance of the live price from the signal's limit entry or
    /// entry zone (1-1000 bps).
    pub max_entry_deviation_bps: u32,
    /// Price cap of immediate entries, which are sent as IOC limits
    /// (0-500 bps).
    pub slippage_bps: u32,
    /// Adverse slippage budgeted for the stop-loss fill when sizing (above
    /// 0, at most 1000 bps). Defaults to 100 when absent. The stop triggers
    /// on the contract (last trade) price and executes at market, so the
    /// fill can be worse than the trigger.
    #[serde(default = "default_stop_slippage_bps")]
    pub stop_slippage_bps: u32,
    /// Maintenance margin assumed when choosing the leverage, in percent of
    /// the position (above 0, at most 10). The symbol's rate from its
    /// leverage bracket is used instead when it is higher.
    pub maintenance_margin_pct: Decimal,
    /// Consecutive losses that start a cooldown (1-50).
    pub cooldown_after_losses: u32,
    /// Cooldown length after the last loss (at most 7 days).
    pub cooldown_ms: u64,
    pub strategy: Strategy,
}

/// Per-channel strategy settings, signed as part of the mandate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Strategy {
    /// How a signal with two entry levels is entered.
    pub entry_mode: EntryMode,
    /// Move the stop-loss to the entry when TP1 is reached.
    pub tp1_moves_sl_to_entry: bool,
    /// Percent of the position closed at TP1, TP2 and so on (at most five
    /// values, each 0-100, summing to at most 100). The rest is the runner,
    /// which only the stop-loss and follow-ups close. See
    /// [`take_profit_orders`].
    pub tp_allocation_pct: Vec<Decimal>,
    /// What a "trim some" follow-up without a percentage does.
    pub trim_some: TrimSome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryMode {
    /// Half of the risk budget at each level; a market level is an IOC now.
    Split,
    /// One order at the better level only: the lower for a buy, the higher
    /// for a sell.
    BestPrice,
    /// Enter now when the live price is inside the zone; otherwise a limit at
    /// the level the price reaches first, or at the better level when the
    /// price is already past the zone.
    MarketIfInside,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrimSome {
    MoveSlToEntry,
    Ignore,
}

impl Default for Strategy {
    fn default() -> Self {
        Self {
            entry_mode: EntryMode::Split,
            tp1_moves_sl_to_entry: true,
            tp_allocation_pct: vec![Decimal::from(50), Decimal::from(50)],
            trim_some: TrimSome::MoveSlToEntry,
        }
    }
}

fn default_stop_slippage_bps() -> u32 {
    100
}

#[derive(Debug, thiserror::Error)]
pub enum MandateError {
    #[error("mandate is larger than {MAX_MANDATE_BYTES} bytes")]
    TooLarge,
    #[error("invalid mandate JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid mandate field: {0}")]
    Invalid(&'static str),
}

impl Mandate {
    /// A mandate with the default limits: 1 % risk per trade, 3 % daily and
    /// 8 % weekly loss, 3 open trades, 10 trades a day, 5x isolated, stop
    /// distance 0.2-10 %, take-profits within 50 %, 60 s signal age, 50 bps
    /// entry deviation, 30 bps entry slippage, 100 bps stop-fill slippage,
    /// 2.5 % assumed maintenance margin, a
    /// 4 h cooldown after 3 losses in a row, and the default [`Strategy`].
    pub fn with_defaults(
        environment: Environment,
        expires_at_ms: u64,
        instruments: Vec<String>,
    ) -> Self {
        Self {
            environment,
            expires_at_ms,
            instruments,
            risk_per_trade_pct: Decimal::ONE,
            daily_loss_pct: Decimal::from(3),
            weekly_loss_pct: Decimal::from(8),
            max_open_positions: 3,
            max_trades_per_day: 10,
            max_leverage: 5,
            sl_min_distance_pct: Decimal::new(2, 1),
            sl_max_distance_pct: Decimal::TEN,
            tp_max_distance_pct: Decimal::from(50),
            max_signal_age_ms: 60_000,
            max_entry_deviation_bps: 50,
            slippage_bps: 30,
            stop_slippage_bps: default_stop_slippage_bps(),
            maintenance_margin_pct: Decimal::new(25, 1),
            cooldown_after_losses: 3,
            cooldown_ms: 4 * 3_600_000,
            strategy: Strategy::default(),
        }
    }

    /// Parses and validates mandate JSON. Unknown fields are refused.
    pub fn from_json(json: &str) -> Result<Self, MandateError> {
        if json.len() > MAX_MANDATE_BYTES {
            return Err(MandateError::TooLarge);
        }
        let mandate: Self = serde_json::from_str(json)?;
        mandate.validate()?;
        Ok(mandate)
    }

    /// Checks every field against its range. [`evaluate_entry`] calls this
    /// too, so a mandate built some other way still fails closed.
    pub fn validate(&self) -> Result<(), MandateError> {
        let check = |ok: bool, field: &'static str| {
            if ok {
                Ok(())
            } else {
                Err(MandateError::Invalid(field))
            }
        };
        let pct = |value: Decimal, max: u32| value > Decimal::ZERO && value <= Decimal::from(max);

        check(self.expires_at_ms > 0, "expires_at_ms")?;
        check(
            !self.instruments.is_empty() && self.instruments.len() <= MAX_INSTRUMENTS,
            "instruments",
        )?;
        for (i, symbol) in self.instruments.iter().enumerate() {
            check(
                Symbol::new(symbol).is_ok() && !self.instruments[..i].contains(symbol),
                "instruments",
            )?;
        }
        check(pct(self.risk_per_trade_pct, 5), "risk_per_trade_pct")?;
        check(
            pct(self.daily_loss_pct, 20) && self.daily_loss_pct >= self.risk_per_trade_pct,
            "daily_loss_pct",
        )?;
        check(
            pct(self.weekly_loss_pct, 50) && self.weekly_loss_pct >= self.daily_loss_pct,
            "weekly_loss_pct",
        )?;
        check(
            (1..=20).contains(&self.max_open_positions),
            "max_open_positions",
        )?;
        check(
            (1..=100).contains(&self.max_trades_per_day),
            "max_trades_per_day",
        )?;
        check((1..=20).contains(&self.max_leverage), "max_leverage")?;
        check(
            pct(self.sl_max_distance_pct, 50)
                && self.sl_min_distance_pct > Decimal::ZERO
                && self.sl_min_distance_pct < self.sl_max_distance_pct,
            "sl distance band",
        )?;
        check(pct(self.tp_max_distance_pct, 100), "tp_max_distance_pct")?;
        check(
            (1..=600_000).contains(&self.max_signal_age_ms),
            "max_signal_age_ms",
        )?;
        check(
            (1..=1000).contains(&self.max_entry_deviation_bps),
            "max_entry_deviation_bps",
        )?;
        check(self.slippage_bps <= 500, "slippage_bps")?;
        check(
            (1..=1000).contains(&self.stop_slippage_bps),
            "stop_slippage_bps",
        )?;
        check(
            pct(self.maintenance_margin_pct, 10),
            "maintenance_margin_pct",
        )?;
        check(
            (1..=50).contains(&self.cooldown_after_losses),
            "cooldown_after_losses",
        )?;
        check(self.cooldown_ms <= 7 * 86_400_000, "cooldown_ms")?;

        let allocation = &self.strategy.tp_allocation_pct;
        check(
            allocation.len() <= MAX_TP_LEVELS
                && allocation
                    .iter()
                    .all(|p| *p >= Decimal::ZERO && *p <= Decimal::ONE_HUNDRED)
                && allocation.iter().sum::<Decimal>() <= Decimal::ONE_HUNDRED,
            "tp_allocation_pct",
        )
    }
}

/// Ledger snapshot the broker passes in. Day and week boundaries are the
/// broker's choice; the percentages of the mandate apply to `equity`.
#[derive(Debug, Clone)]
pub struct RiskState {
    pub halted: bool,
    /// Realised PnL of copied trades today (negative = loss).
    pub realized_pnl_today: Decimal,
    /// Realised PnL of copied trades this week (negative = loss).
    pub realized_pnl_week: Decimal,
    /// Copied trades that are open or still have pending entry orders.
    pub open_trades: Vec<Trade>,
    /// Signals accepted today; a signal with two legs counts once.
    pub trades_today: u32,
    pub consecutive_losses: u32,
    /// Unix milliseconds of the last losing close.
    pub last_loss_at_ms: Option<u64>,
    pub equity: Decimal,
    /// USDT free for margin and opening fees.
    pub available_balance: Decimal,
}

/// One copied trade: a position, pending entry orders, or both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trade {
    pub symbol: Symbol,
    /// Channel the signal came from.
    pub channel: String,
    pub side: jarvis_weex::PositionSide,
    /// Average fill price of the filled quantity; the planned entry while
    /// nothing is filled.
    pub entry: Decimal,
    /// The stop-loss currently on the exchange.
    pub sl: Decimal,
    /// Filled quantity; zero while only entry orders are pending.
    pub quantity: Decimal,
    /// Worst-case loss to the stop-loss of the filled quantity and of every
    /// pending entry order, fees included. Zero only once the stop protects
    /// the entry and no entry order is pending.
    pub open_risk: Decimal,
    /// WEEX position id once something is filled.
    pub position_id: Option<u64>,
    /// Client order ids of entry orders that are not filled yet.
    pub pending_entries: Vec<jarvis_weex::ClientOrderId>,
    /// WEEX order ids of the trade's stop-loss orders (one per filled leg
    /// when the legs carried their own stop).
    pub sl_order_ids: Vec<u64>,
    /// WEEX order ids of the trade's open take-profit orders.
    pub tp_order_ids: Vec<u64>,
}

/// Best bid and ask of one symbol, at the symbol's price precision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quote {
    pub bid: Decimal,
    pub ask: Decimal,
}

impl Quote {
    /// Positive, not crossed, and on the price grid.
    fn is_valid(self, price_precision: u32) -> bool {
        self.bid > Decimal::ZERO
            && self.ask >= self.bid
            && self.bid.round_dp(price_precision) == self.bid
            && self.ask.round_dp(price_precision) == self.ask
    }
}

/// Market snapshot for the signal's symbol.
#[derive(Debug, Clone)]
pub struct Market {
    /// Where the orders would go.
    pub environment: jarvis_weex::Environment,
    /// Rules of the signal's symbol from `exchangeInfo`; `None` when WEEX did
    /// not list it.
    pub rules: Option<jarvis_weex::math::SymbolRules>,
    pub quote: Quote,
    /// The account's taker fee; the symbol's fee is used when it is higher.
    pub taker_fee: Decimal,
    /// Maintenance margin rate of the symbol's first leverage bracket, in
    /// percent, when known. The mandate's rate applies when it is higher.
    pub maintenance_margin_pct: Option<Decimal>,
}

/// A parsed entry signal with what the broker knows about its message.
#[derive(Debug, Clone)]
pub struct Signal {
    /// Stable key of the message (for example a hash of source, channel and
    /// message id). Client order ids derive from it.
    pub key: String,
    pub channel: String,
    /// Unix milliseconds the message was posted, from the chat server.
    pub posted_at_ms: u64,
    pub intent: jarvis_signal_template::Intent,
}

/// Why a signal or follow-up was refused. The first failing check wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum Reject {
    #[error("mandate is invalid")]
    InvalidMandate,
    #[error("copier is halted")]
    Halted,
    #[error("mandate has expired")]
    Expired,
    #[error("mandate is for another environment")]
    EnvironmentMismatch,
    /// The week's loss reached the limit: disable the mandate.
    #[error("weekly loss limit reached")]
    WeeklyLimit,
    #[error("account state is invalid")]
    InvalidState,
    #[error("instrument is not in the mandate")]
    InstrumentNotAllowed,
    #[error("no symbol rules for the instrument")]
    SymbolRulesMissing,
    #[error("market data is invalid")]
    InvalidMarket,
    #[error("stop-loss is missing")]
    SlMissing,
    #[error("stop-loss is on the wrong side of the price")]
    SlWrongSide,
    #[error("stop-loss distance is outside the allowed band")]
    SlDistance,
    #[error("take-profit is too far from the live price")]
    TpDistance,
    #[error("signal is too old")]
    SignalTooOld,
    #[error("signal post time is ahead of the clock")]
    SignalFromFuture,
    #[error("more take-profits than supported")]
    TooManyTakeProfits,
    #[error("entry levels are inconsistent")]
    InvalidLevels,
    #[error("entry is too far from the live price")]
    EntryDeviation,
    #[error("entry fill would be beyond the first take-profit")]
    EntryBeyondTp,
    #[error("no usable leverage")]
    Leverage,
    #[error("position size is below the minimum order")]
    SizeBelowMin,
    #[error("liquidation would come before the stop-loss")]
    LiquidationBeforeSl,
    #[error("too many open copied trades")]
    OpenPositionsLimit,
    #[error("a copied trade on this instrument is already open")]
    InstrumentAlreadyOpen,
    #[error("daily loss budget exhausted")]
    DailyBudget,
    #[error("daily trade count reached")]
    TradesPerDay,
    #[error("cooldown after consecutive losses")]
    Cooldown,
    #[error("weekly loss budget exhausted")]
    WeeklyBudget,
    #[error("change would increase risk")]
    RiskIncreasing,
    #[error("new stop-loss is beyond the live price")]
    StopBeyondMarket,
    #[error("follow-up value is invalid")]
    InvalidFollowup,
}

impl Reject {
    /// True when the broker must disable the mandate until a new one is
    /// signed.
    pub fn auto_disable(self) -> bool {
        self == Self::WeeklyLimit
    }
}

/// True when the week's realised loss reached the weekly limit. The broker
/// should also check this after every realised loss, not only on signals.
/// A non-positive equity is a bad read, not a breach: it returns `false`, and
/// [`evaluate_entry`] refuses entries with it as [`Reject::InvalidState`].
pub fn weekly_limit_reached(mandate: &Mandate, state: &RiskState) -> bool {
    if state.equity <= Decimal::ZERO {
        return false;
    }
    match pct_of(state.equity, mandate.weekly_loss_pct) {
        Some(limit) => loss(state.realized_pnl_week) >= limit,
        None => true,
    }
}

/// `value × pct / 100`, `None` on overflow.
fn pct_of(value: Decimal, pct: Decimal) -> Option<Decimal> {
    value.checked_mul(pct)?.checked_div(Decimal::ONE_HUNDRED)
}

/// A realised PnL as a non-negative loss; profits do not extend budgets.
fn loss(pnl: Decimal) -> Decimal {
    (-pnl).max(Decimal::ZERO)
}

/// `|level − reference| / reference` in percent, `None` on overflow or a
/// non-positive reference.
fn distance_pct(level: Decimal, reference: Decimal) -> Option<Decimal> {
    if reference <= Decimal::ZERO {
        return None;
    }
    level
        .checked_sub(reference)?
        .abs()
        .checked_div(reference)?
        .checked_mul(Decimal::ONE_HUNDRED)
}
