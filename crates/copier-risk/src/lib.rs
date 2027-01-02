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

pub use jarvis_copier_protocol::{
    EntryMode, Environment, Mandate, MandateError, Reject, Strategy, TrimSome, MAX_INSTRUMENTS,
    MAX_MANDATE_BYTES, MAX_TP_LEVELS,
};

mod entry;
mod manage;
#[cfg(test)]
mod tests;

pub use entry::{evaluate_entry, take_profit_orders, EntryPlan, MAX_CLOCK_SKEW_MS};
pub use manage::{evaluate_followup, flatten, FollowupPlan, ManagementStep};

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
    /// Maintenance margin rate of the symbol for the largest position that is
    /// possible here, in percent, when known. The mandate's rate applies when
    /// it is higher.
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

/// The mandate's environment is the one the market data came from.
fn is_venue(environment: Environment, venue: jarvis_weex::Environment) -> bool {
    matches!(
        (environment, venue),
        (
            Environment::Simulation,
            jarvis_weex::Environment::Simulation
        ) | (
            Environment::Production,
            jarvis_weex::Environment::Production
        )
    )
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
