//! Typed strategy configurations.
//!
//! A [`StrategyConfig`] is one version of one strategy: which code-defined
//! [`SignalId`] conditions must all hold to enter, how big to enter, and when
//! to exit. Configs may be proposed by a learning step, so
//! [`StrategyConfig::validate`] refuses (never clamps) every value outside
//! the code bounds in [`crate::strategy::bounds`] intersected with the
//! bounds of the config's [`Family`], and every filter override that would
//! loosen the mandate's [`FilterRules`].
//!
//! Configs are parsed with unknown fields denied, so a misspelt field is an
//! error rather than a silently ignored setting. Durations are whole seconds.

use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use time::Duration;

use crate::copy::GateRules;
use crate::filter::{FilterRules, Loosening};
use crate::paper::CostModel;
use crate::signals::{self, Series, SignalId};
use crate::strategy::{bounds, within, ExitRules, OutOfBounds};

/// Strategy families from the strategy research.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    /// Graduated survivor momentum: hours-old tokens making new highs.
    A,
    /// Base reclaim: a dumped token breaking out of a tight range.
    B,
    /// Trend following on established tokens, days to weeks.
    C,
    /// Copy trading: a followed wallet's buy is the entry signal (see
    /// [`crate::copy`]). Needs a [`CopyParams`] block; entry conditions are
    /// optional confirmations.
    Copy,
    /// Hourly volume and buying picking up on a token that holds its price
    /// and liquidity. Only seeded when the owner's profile opts in.
    Trend,
}

/// Per-family bounds, narrower than the code bounds.
struct FamilyBounds {
    signals: &'static [SignalId],
    /// Fewest entry conditions; the most is [`bounds::ENTRY_CONDITIONS`].
    min_entry: usize,
    /// Each group needs at least one entry condition.
    required: &'static [&'static [SignalId]],
    max_hold: (Duration, Duration),
    entries_per_day: (u32, u32),
}

impl Family {
    fn bounds(self) -> FamilyBounds {
        use SignalId::*;
        match self {
            Family::A => FamilyBounds {
                min_entry: bounds::ENTRY_CONDITIONS.0,
                required: &[],
                signals: &[
                    Return15m,
                    Return1h,
                    PriceVsSma30m,
                    BreakoutHigh1h,
                    DrawdownFromHigh,
                    LiquidityChange1h,
                    LiquidityDrawdownFromPeak,
                    PoolAgeMinutes,
                ],
                max_hold: (Duration::minutes(15), Duration::hours(24)),
                entries_per_day: (1, 6),
            },
            Family::B => FamilyBounds {
                min_entry: bounds::ENTRY_CONDITIONS.0,
                required: &[],
                signals: &[
                    Return1h,
                    Return6h,
                    Return24h,
                    BreakoutHigh2h,
                    RangeWidth2h,
                    DrawdownFromHigh,
                    LiquidityChange2h,
                    LiquidityDrawdownFromPeak,
                    PoolAgeMinutes,
                ],
                max_hold: (Duration::hours(1), Duration::days(3)),
                entries_per_day: (1, 4),
            },
            Family::C => FamilyBounds {
                min_entry: bounds::ENTRY_CONDITIONS.0,
                required: &[],
                signals: &[
                    Return24h,
                    PriceVsSma20d,
                    BreakoutHigh10d,
                    DrawdownFromHigh,
                    LiquidityDrawdownFromPeak,
                    PoolAgeMinutes,
                ],
                max_hold: (Duration::days(1), bounds::CONFIG_MAX_HOLD.1),
                entries_per_day: (1, 2),
            },
            Family::Copy => FamilyBounds {
                min_entry: 0,
                required: &[],
                signals: &[
                    Return15m,
                    Return1h,
                    DrawdownFromHigh,
                    LiquidityChange1h,
                    LiquidityDrawdownFromPeak,
                    PoolAgeMinutes,
                ],
                max_hold: (Duration::minutes(5), Duration::hours(24)),
                entries_per_day: (1, 10),
            },
            // Activity alone is the cheapest thing to fake: it must come
            // with price and liquidity holding up.
            Family::Trend => FamilyBounds {
                min_entry: bounds::ENTRY_CONDITIONS.0,
                required: &[
                    &SignalId::ACTIVITY,
                    &[
                        Return15m,
                        Return1h,
                        PriceVsSma30m,
                        BreakoutHigh1h,
                        DrawdownFromHigh,
                    ],
                    &[LiquidityChange1h, LiquidityDrawdownFromPeak],
                ],
                signals: &[
                    Return15m,
                    Return1h,
                    PriceVsSma30m,
                    BreakoutHigh1h,
                    DrawdownFromHigh,
                    LiquidityChange1h,
                    LiquidityDrawdownFromPeak,
                    PoolAgeMinutes,
                    VolumeAccel1h,
                    BuyRatio1h,
                    TxnsAccel1h,
                    VolumeToLiquidity1h,
                ],
                max_hold: (Duration::minutes(15), Duration::hours(24)),
                entries_per_day: (1, 6),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    /// Strictly above `a`.
    Gt,
    /// Strictly below `a`.
    Lt,
    /// Within `a..=b`.
    Between,
}

/// One entry condition. `b` is required for `between` and refused otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    pub signal: SignalId,
    pub op: Op,
    pub a: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b: Option<i64>,
}

impl Condition {
    /// Whether the condition holds at the series' latest observation up to
    /// `now`. A signal without a value never holds.
    pub fn holds(&self, series: &Series, now: time::OffsetDateTime) -> bool {
        let Some(v) = signals::compute(self.signal, series, now) else {
            return false;
        };
        match (self.op, self.b) {
            (Op::Gt, _) => v > self.a,
            (Op::Lt, _) => v < self.a,
            (Op::Between, Some(b)) => (self.a..=b).contains(&v),
            (Op::Between, None) => false,
        }
    }

    fn is_valid(&self) -> bool {
        let (min, max) = self.signal.range();
        let in_range = |v: i64| (min..=max).contains(&v);
        match (self.op, self.b) {
            (Op::Gt | Op::Lt, None) => in_range(self.a),
            (Op::Between, Some(b)) => in_range(self.a) && in_range(b) && self.a <= b,
            _ => false,
        }
    }
}

/// Stricter-only overrides of the mandate's filter rules. Unset fields keep
/// the mandate's value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_liquidity_usd: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_pool_age_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_top_holders_share: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sell_impact_bps: Option<u32>,
}

/// One version of one strategy. Units are basis points unless the name says
/// otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyConfig {
    /// `^[a-z0-9-]{1,32}$`, stable across versions.
    pub id: String,
    pub version: u32,
    /// The version this one was derived from; always lower than `version`.
    pub parent: Option<u32>,
    pub family: Family,
    /// All must hold (AND).
    pub entry: Vec<Condition>,
    /// Entry size as a share of the mandate's maximum position value.
    pub position_share_bps: u32,
    /// Entry size cap as a share of pool liquidity.
    pub max_liquidity_share_bps: u32,
    pub take_profit_bps: u32,
    pub stop_loss_bps: u32,
    pub trailing_stop_bps: Option<u32>,
    pub liquidity_drop_exit_bps: u32,
    pub max_hold_secs: u64,
    pub entry_slippage_bps: u32,
    pub exit_slippage_bps: u32,
    /// Entries across all tokens per UTC date.
    pub max_entries_per_day: u32,
    /// Minimum time between leaving a token and entering it again.
    pub token_cooldown_secs: u64,
    #[serde(default)]
    pub filters: FilterOverrides,
    /// Required for [`Family::Copy`], refused for every other family. Never
    /// serialized when absent, so configs without it keep their recorded
    /// JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<CopyParams>,
}

/// When a copy strategy follows a leader's swap. Each bound's loose end is
/// the default, so a proposed config can only tighten these. Every field
/// but the two gate raises is required in JSON: a proposal that leaves one
/// out is refused rather than silently reset to the loose default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyParams {
    /// Skip when our quoted price is this far above the leader's.
    pub max_chase_bps: u32,
    /// Skip a leader swap older than this when detected.
    pub max_signal_age_secs: u64,
    /// Simulated time from detection to our fill.
    pub decision_delay_ms: u64,
    /// Exit when the leader sold at least this share of its position.
    pub leader_exit_share_bps: u32,
    /// Skip a leader buy smaller than this.
    pub min_leader_buy_lamports: u64,
    /// Raise the profile's copy gate thresholds (see [`Self::gates`]).
    /// Absent: the profile's own; never serialized when absent, so configs
    /// without them keep their recorded JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_leader_hold_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_launch_age_secs: Option<u64>,
}

impl Default for CopyParams {
    fn default() -> Self {
        Self {
            max_chase_bps: copy_bounds::MAX_CHASE_BPS.1,
            max_signal_age_secs: copy_bounds::MAX_SIGNAL_AGE_SECS.1,
            decision_delay_ms: copy_bounds::DECISION_DELAY_MS.0,
            leader_exit_share_bps: copy_bounds::LEADER_EXIT_SHARE_BPS.1,
            min_leader_buy_lamports: copy_bounds::MIN_LEADER_BUY_LAMPORTS.0,
            min_leader_hold_secs: None,
            min_launch_age_secs: None,
        }
    }
}

/// Code-fixed [`CopyParams`] bounds; the default is the loose end of each.
pub mod copy_bounds {
    pub const MAX_CHASE_BPS: (u32, u32) = (100, 1_500);
    pub const MAX_SIGNAL_AGE_SECS: (u64, u64) = (10, 120);
    /// A longer delay is a more pessimistic fill.
    pub const DECISION_DELAY_MS: (u64, u64) = (2_000, 30_000);
    pub const LEADER_EXIT_SHARE_BPS: (u32, u32) = (1_000, 5_000);
    /// 0.2 SOL to 100 SOL.
    pub const MIN_LEADER_BUY_LAMPORTS: (u64, u64) = (200_000_000, 100_000_000_000);
    /// The gate raises: from the code floors to a day.
    pub const MIN_LEADER_HOLD_SECS: (u64, u64) = (crate::copy::MIN_LEADER_HOLD_SECS, 86_400);
    pub const MIN_LAUNCH_AGE_SECS: (u64, u64) = (crate::copy::MIN_LAUNCH_AGE_SECS, 86_400);
}

impl CopyParams {
    fn validate(&self) -> Result<(), OutOfBounds> {
        use copy_bounds::*;
        within("max_chase_bps", self.max_chase_bps, MAX_CHASE_BPS)?;
        within(
            "max_signal_age_secs",
            self.max_signal_age_secs,
            MAX_SIGNAL_AGE_SECS,
        )?;
        within(
            "decision_delay_ms",
            self.decision_delay_ms,
            DECISION_DELAY_MS,
        )?;
        within(
            "leader_exit_share_bps",
            self.leader_exit_share_bps,
            LEADER_EXIT_SHARE_BPS,
        )?;
        within(
            "min_leader_buy_lamports",
            self.min_leader_buy_lamports,
            MIN_LEADER_BUY_LAMPORTS,
        )?;
        if let Some(secs) = self.min_leader_hold_secs {
            within("min_leader_hold_secs", secs, MIN_LEADER_HOLD_SECS)?;
        }
        if let Some(secs) = self.min_launch_age_secs {
            within("min_launch_age_secs", secs, MIN_LAUNCH_AGE_SECS)?;
        }
        Ok(())
    }

    /// The profile's gate thresholds, raised by this config's: it can only
    /// make them stricter.
    pub fn gates(&self, profile: GateRules) -> GateRules {
        let raise = |floor: Duration, secs: Option<u64>| {
            secs.and_then(|s| i64::try_from(s).ok())
                .map_or(floor, |s| floor.max(Duration::seconds(s)))
        };
        GateRules {
            min_leader_hold: raise(profile.min_leader_hold, self.min_leader_hold_secs),
            min_launch_age: raise(profile.min_launch_age, self.min_launch_age_secs),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("strategy id must match ^[a-z0-9-]{{1,32}}$")]
    InvalidId,
    #[error(transparent)]
    OutOfBounds(#[from] OutOfBounds),
    #[error("signal {signal:?} is not allowed for family {family:?}")]
    SignalNotAllowed { signal: SignalId, family: Family },
    #[error("entry condition {index} is malformed or outside its signal's range")]
    InvalidCondition { index: usize },
    #[error("family {family:?} needs an entry condition on each of its required signal groups")]
    MissingSignal { family: Family },
    #[error(transparent)]
    Loosening(#[from] Loosening),
}

impl StrategyConfig {
    /// Refuse anything outside code bounds ∩ family bounds, or a filter
    /// override looser than the mandate's `base` rules. Nothing is clamped:
    /// an invalid config is an error, never a corrected config. On success
    /// returns `base` tightened by the overrides.
    pub fn validate(&self, base: &FilterRules) -> Result<FilterRules, ConfigError> {
        use bounds::*;
        let valid_id = (1..=32).contains(&self.id.len())
            && self
                .id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
        if !valid_id {
            return Err(ConfigError::InvalidId);
        }
        let family = self.family.bounds();
        within("version", self.version, (1, u32::MAX))?;
        if let Some(parent) = self.parent {
            within("parent", parent, (1, self.version - 1))?;
        }
        within(
            "entry",
            self.entry.len(),
            (family.min_entry, ENTRY_CONDITIONS.1),
        )?;
        for (index, c) in self.entry.iter().enumerate() {
            if !family.signals.contains(&c.signal) {
                return Err(ConfigError::SignalNotAllowed {
                    signal: c.signal,
                    family: self.family,
                });
            }
            if !c.is_valid() {
                return Err(ConfigError::InvalidCondition { index });
            }
        }
        let covered = |group: &&[SignalId]| self.entry.iter().any(|c| group.contains(&c.signal));
        if !family.required.iter().all(covered) {
            return Err(ConfigError::MissingSignal {
                family: self.family,
            });
        }
        within(
            "position_share_bps",
            self.position_share_bps,
            POSITION_SHARE_BPS,
        )?;
        within(
            "max_liquidity_share_bps",
            self.max_liquidity_share_bps,
            LIQUIDITY_SHARE_BPS,
        )?;
        within("take_profit_bps", self.take_profit_bps, TAKE_PROFIT_BPS)?;
        within("stop_loss_bps", self.stop_loss_bps, STOP_LOSS_BPS)?;
        if let Some(trail) = self.trailing_stop_bps {
            within("trailing_stop_bps", trail, TRAILING_STOP_BPS)?;
        }
        within(
            "liquidity_drop_exit_bps",
            self.liquidity_drop_exit_bps,
            LIQUIDITY_DROP_BPS,
        )?;
        let max_hold = (
            CONFIG_MAX_HOLD.0.max(family.max_hold.0),
            CONFIG_MAX_HOLD.1.min(family.max_hold.1),
        );
        within("max_hold_secs", secs(self.max_hold_secs), max_hold)?;
        within(
            "entry_slippage_bps",
            self.entry_slippage_bps,
            ENTRY_SLIPPAGE_BPS,
        )?;
        within(
            "exit_slippage_bps",
            self.exit_slippage_bps,
            EXIT_SLIPPAGE_BPS,
        )?;
        let entries = (
            ENTRIES_PER_DAY.0.max(family.entries_per_day.0),
            ENTRIES_PER_DAY.1.min(family.entries_per_day.1),
        );
        within("max_entries_per_day", self.max_entries_per_day, entries)?;
        within(
            "token_cooldown_secs",
            secs(self.token_cooldown_secs),
            TOKEN_COOLDOWN,
        )?;
        match (self.family, &self.copy) {
            (Family::Copy, Some(copy)) => copy.validate()?,
            (Family::Copy, None) | (_, Some(_)) => return Err(OutOfBounds { field: "copy" }.into()),
            _ => {}
        }
        Ok(self.filter_rules(base)?)
    }

    /// The mandate's `base` rules with this config's overrides applied, or
    /// the first override that would loosen them.
    fn filter_rules(&self, base: &FilterRules) -> Result<FilterRules, Loosening> {
        let f = &self.filters;
        let mut rules = base.clone();
        if let Some(v) = f.min_liquidity_usd {
            rules.min_liquidity_usd = v;
        }
        if let Some(v) = f.min_pool_age_secs {
            rules.min_pool_age = secs(v);
        }
        if let Some(v) = f.max_top_holders_share {
            rules.max_top_holders_share = v;
        }
        if let Some(v) = f.max_sell_impact_bps {
            rules.max_sell_impact_bps = v;
        }
        base.tighten(rules)
    }

    /// All entry conditions hold at `now`. Never for [`Family::Copy`]: its
    /// entries come from a leader's buy, not from the series.
    pub fn entry_signal(&self, series: &Series, now: time::OffsetDateTime) -> bool {
        self.family != Family::Copy && self.entry.iter().all(|c| c.holds(series, now))
    }

    pub fn exit_rules(&self) -> ExitRules {
        ExitRules {
            take_profit_bps: self.take_profit_bps,
            stop_loss_bps: self.stop_loss_bps,
            trailing_stop_bps: self.trailing_stop_bps,
            liquidity_drop_exit_bps: self.liquidity_drop_exit_bps,
            max_hold: secs(self.max_hold_secs),
        }
    }

    pub fn token_cooldown(&self) -> Duration {
        secs(self.token_cooldown_secs)
    }

    /// USD to spend on an entry: the config's share of the mandate's
    /// `max_position_usd`, capped by its share of pool liquidity and rounded
    /// down to cents. `None` when that is nothing or overflows.
    pub fn entry_size(&self, liquidity_usd: Decimal, max_position_usd: Decimal) -> Option<Decimal> {
        let bps = Decimal::from(10_000);
        let by_mandate =
            max_position_usd.checked_mul(Decimal::from(self.position_share_bps))? / bps;
        let by_liquidity =
            liquidity_usd.checked_mul(Decimal::from(self.max_liquidity_share_bps))? / bps;
        // Round down: rounding up could exceed the mandate limit by a cent.
        let size = by_mandate
            .min(by_liquidity)
            .round_dp_with_strategy(2, RoundingStrategy::ToZero);
        (size > Decimal::ZERO).then_some(size)
    }

    /// `size` cut so the trade risks at most `max_risk_bps` (never above
    /// [`bounds::RISK_PER_TRADE_BPS`]) of `equity_usd`, rounded down to
    /// cents. `None` when nothing is left, the equity is gone or the numbers
    /// overflow.
    ///
    /// Risk is [`loss_at_stop`] of the trade's cost (size and entry fees).
    /// A price gap past the stop between two observations can still lose
    /// more, and so can the fees of failed attempts (at most one per tick,
    /// until the position is stuck), which are not counted here.
    pub fn risk_capped_size(
        &self,
        size: Decimal,
        costs: &CostModel,
        equity_usd: Decimal,
        max_risk_bps: u32,
    ) -> Option<Decimal> {
        let max_risk_bps = max_risk_bps.min(bounds::RISK_PER_TRADE_BPS.1);
        let cap = equity_usd.checked_mul(Decimal::from(max_risk_bps))? / BPS;
        self.size_within(size, costs, cap)
    }

    /// `size` cut so that the open positions, which already risk
    /// `open_risk_usd` (the sum of their [`open_risk`]), and this trade
    /// together risk at most `max_total_risk_bps` (never above
    /// [`bounds::TOTAL_RISK_BPS`]) of `equity_usd`, rounded down to cents.
    /// The trade's risk is as in [`Self::risk_capped_size`]. `None` when
    /// nothing fits or the numbers overflow.
    pub fn total_risk_capped_size(
        &self,
        size: Decimal,
        costs: &CostModel,
        equity_usd: Decimal,
        open_risk_usd: Decimal,
        max_total_risk_bps: u32,
    ) -> Option<Decimal> {
        let max_total_risk_bps = max_total_risk_bps.min(bounds::TOTAL_RISK_BPS.1);
        let cap = equity_usd.checked_mul(Decimal::from(max_total_risk_bps))? / BPS;
        self.size_within(size, costs, cap.checked_sub(open_risk_usd)?)
    }

    /// The largest `size` up to the given one, in cents, whose
    /// [`loss_at_stop`] stays within `budget_usd`.
    fn size_within(
        &self,
        size: Decimal,
        costs: &CostModel,
        budget_usd: Decimal,
    ) -> Option<Decimal> {
        let loss = loss_share(Some(self));
        let fees = attempt_fees(costs)?;
        // loss_at_stop(size + fees) = (size + fees) x loss + fees <= budget
        let max_size = budget_usd
            .checked_sub(fees.checked_mul(Decimal::ONE + loss)?)?
            .checked_div(loss)?;
        let size = size
            .min(max_size)
            .round_dp_with_strategy(2, RoundingStrategy::ToZero);
        (size > Decimal::ZERO).then_some(size)
    }
}

const BPS: Decimal = Decimal::from_parts(10_000, 0, 0, false, 0);

/// The share of its cost a position loses when its stop is hit: the stop
/// loss plus the exit slippage allowance, at most all of it. `None` (no
/// usable stop) or a zero stop: all of it.
fn loss_share(stop: Option<&StrategyConfig>) -> Decimal {
    let loss_bps = match stop {
        Some(c) if c.stop_loss_bps > 0 => c.stop_loss_bps.saturating_add(c.exit_slippage_bps),
        _ => 10_000,
    };
    Decimal::from(loss_bps.min(10_000)) / BPS
}

/// Network and priority fee of one attempt.
fn attempt_fees(costs: &CostModel) -> Option<Decimal> {
    costs.network_fee_usd.checked_add(costs.priority_fee_usd)
}

/// What a position that cost `cost_usd` (size and entry fees) loses when the
/// stop of `stop` is hit: the stop loss plus the exit slippage allowance on
/// its cost (the stop already measures the pool fee and price impact), plus
/// the exit fees. Without a usable stop the whole cost counts. `None` when
/// the numbers overflow.
pub fn loss_at_stop(
    stop: Option<&StrategyConfig>,
    cost_usd: Decimal,
    costs: &CostModel,
) -> Option<Decimal> {
    cost_usd
        .checked_mul(loss_share(stop))?
        .checked_add(attempt_fees(costs)?)
}

/// What an open position counts against the total risk limit. With a
/// value (`value_usd`, what selling it would return, as the paper equity
/// counts it): from that value down to its [`loss_at_stop`], never below
/// zero, so a gain above the cost counts and a loss already taken does not.
/// Fails closed where that is unsure. Without a price (`None`; the equity
/// counts it at zero, but the price can come back) it counts as if worth
/// the higher of its cost and `peak_value_usd`, the highest value seen
/// since entry; never priced since entry, as if worth its cost. Without a
/// usable stop (`stop` is `None`) it counts at least its whole cost plus the
/// exit fees. `None` when the numbers overflow.
pub fn open_risk(
    stop: Option<&StrategyConfig>,
    cost_usd: Decimal,
    value_usd: Option<Decimal>,
    peak_value_usd: Option<Decimal>,
    costs: &CostModel,
) -> Option<Decimal> {
    let at_stop = loss_at_stop(stop, cost_usd, costs)?;
    let value =
        value_usd.unwrap_or_else(|| peak_value_usd.map_or(cost_usd, |peak| peak.max(cost_usd)));
    let risk = value
        .checked_sub(cost_usd)?
        .checked_add(at_stop)?
        .max(Decimal::ZERO);
    Some(if stop.is_none() {
        risk.max(at_stop)
    } else {
        risk
    })
}

/// Seconds as a duration; values beyond `i64` saturate (and fail any bound).
fn secs(value: u64) -> Duration {
    i64::try_from(value).map_or(Duration::MAX, Duration::seconds)
}

/// Version-1 seed configs for families A, B and C. Sizes assume the
/// mandate's per-position limit is the intended trade size.
pub fn seeds() -> [StrategyConfig; 3] {
    use SignalId::*;
    let cond = |signal, op, a, b| Condition { signal, op, a, b };
    let hour = 3_600;
    let day = 24 * hour;
    [
        StrategyConfig {
            id: "a-survivor-momentum".to_owned(),
            version: 1,
            parent: None,
            family: Family::A,
            entry: vec![
                cond(PoolAgeMinutes, Op::Between, 30, Some(24 * 60)),
                cond(PriceVsSma30m, Op::Gt, 0, None),
                cond(BreakoutHigh1h, Op::Gt, 0, None),
                cond(Return1h, Op::Between, 1_000, Some(8_000)),
                cond(LiquidityChange1h, Op::Gt, 0, None),
                cond(LiquidityDrawdownFromPeak, Op::Lt, 2_000, None),
            ],
            position_share_bps: 10_000,
            max_liquidity_share_bps: 100,
            // No partial exits yet: a wide target, and the trail locks in gains.
            take_profit_bps: 15_000,
            stop_loss_bps: 2_000,
            trailing_stop_bps: Some(2_500),
            liquidity_drop_exit_bps: 3_000,
            max_hold_secs: 6 * hour,
            entry_slippage_bps: 150,
            exit_slippage_bps: 800,
            max_entries_per_day: 4,
            token_cooldown_secs: 6 * hour,
            filters: FilterOverrides {
                min_liquidity_usd: Some(Decimal::from(50_000)),
                ..FilterOverrides::default()
            },
            copy: None,
        },
        StrategyConfig {
            id: "b-base-reclaim".to_owned(),
            version: 1,
            parent: None,
            family: Family::B,
            entry: vec![
                cond(PoolAgeMinutes, Op::Between, 6 * 60, Some(72 * 60)),
                cond(DrawdownFromHigh, Op::Gt, 6_000, None),
                cond(RangeWidth2h, Op::Lt, 3_000, None),
                cond(BreakoutHigh2h, Op::Gt, 0, None),
                cond(LiquidityChange2h, Op::Between, -1_500, Some(1_500)),
            ],
            position_share_bps: 10_000,
            max_liquidity_share_bps: 100,
            take_profit_bps: 3_500,
            stop_loss_bps: 1_800,
            trailing_stop_bps: None,
            liquidity_drop_exit_bps: 2_500,
            max_hold_secs: day,
            entry_slippage_bps: 150,
            exit_slippage_bps: 800,
            max_entries_per_day: 2,
            token_cooldown_secs: day,
            filters: FilterOverrides {
                min_liquidity_usd: Some(Decimal::from(50_000)),
                min_pool_age_secs: Some(6 * hour),
                ..FilterOverrides::default()
            },
            copy: None,
        },
        StrategyConfig {
            id: "c-established-trend".to_owned(),
            version: 1,
            parent: None,
            family: Family::C,
            entry: vec![
                cond(PoolAgeMinutes, Op::Gt, 14 * 24 * 60, None),
                cond(PriceVsSma20d, Op::Gt, 0, None),
                cond(BreakoutHigh10d, Op::Gt, 0, None),
            ],
            position_share_bps: 10_000,
            max_liquidity_share_bps: 50,
            // Let winners run; the trail stands in for "close below the
            // 10-day low" until exits can use signals.
            take_profit_bps: 100_000,
            stop_loss_bps: 2_500,
            trailing_stop_bps: Some(3_000),
            liquidity_drop_exit_bps: 3_000,
            max_hold_secs: 30 * day,
            entry_slippage_bps: 100,
            exit_slippage_bps: 500,
            max_entries_per_day: 2,
            token_cooldown_secs: 7 * day,
            filters: FilterOverrides {
                min_liquidity_usd: Some(Decimal::from(250_000)),
                min_pool_age_secs: Some(14 * day),
                ..FilterOverrides::default()
            },
            copy: None,
        },
    ]
}

/// Version-1 seed config for the trend family. Recorded only when the
/// owner's profile opts in, and never enabled by seeding.
pub fn trend_seed() -> StrategyConfig {
    use SignalId::*;
    let cond = |signal, op, a, b| Condition { signal, op, a, b };
    let hour = 3_600;
    StrategyConfig {
        id: "t-volume-trend".to_owned(),
        version: 1,
        parent: None,
        family: Family::Trend,
        entry: vec![
            cond(PoolAgeMinutes, Op::Between, 60, Some(72 * 60)),
            // Last hour's volume at least 1.5x its 6-hour hourly average ...
            cond(VolumeAccel1h, Op::Gt, 5_000, None),
            // ... and at least 20% of the pool, mostly but not only buys.
            cond(VolumeToLiquidity1h, Op::Gt, 2_000, None),
            cond(BuyRatio1h, Op::Between, 5_500, Some(8_500)),
            // Price follows without having run away yet.
            cond(Return1h, Op::Between, 500, Some(5_000)),
            cond(LiquidityChange1h, Op::Gt, 0, None),
            cond(LiquidityDrawdownFromPeak, Op::Lt, 2_000, None),
        ],
        position_share_bps: 10_000,
        max_liquidity_share_bps: 100,
        take_profit_bps: 10_000,
        stop_loss_bps: 2_000,
        trailing_stop_bps: Some(2_500),
        liquidity_drop_exit_bps: 3_000,
        max_hold_secs: 6 * hour,
        entry_slippage_bps: 150,
        exit_slippage_bps: 800,
        max_entries_per_day: 4,
        token_cooldown_secs: 6 * hour,
        filters: FilterOverrides {
            min_liquidity_usd: Some(Decimal::from(50_000)),
            ..FilterOverrides::default()
        },
        copy: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::tests::rules;
    use crate::testutil::{costs, d, Rng};

    fn config() -> StrategyConfig {
        seeds()[0].clone()
    }

    #[test]
    fn seeds_validate_and_only_tighten() {
        let base = rules();
        for seed in seeds() {
            let tight = seed.validate(&base).expect("seed validates");
            assert_eq!(base.tighten(tight.clone()), Ok(tight));
        }
    }

    #[test]
    fn json_round_trips_and_denies_unknown_fields() {
        for seed in seeds() {
            let json = serde_json::to_string(&seed).unwrap();
            assert_eq!(serde_json::from_str::<StrategyConfig>(&json).unwrap(), seed);
            let extra = json.replacen('{', r#"{"max_position_usd":"1000","#, 1);
            assert!(serde_json::from_str::<StrategyConfig>(&extra).is_err());
        }
        let bad_cond = r#"{"signal":"return1h","op":"gt","a":1,"bonus":2}"#;
        assert!(serde_json::from_str::<Condition>(bad_cond).is_err());
        let bad_signal = r#"{"signal":"buys_5m","op":"gt","a":1}"#;
        assert!(serde_json::from_str::<Condition>(bad_signal).is_err());
        let bad_filter = r#"{"allowed_extensions":[]}"#;
        assert!(serde_json::from_str::<FilterOverrides>(bad_filter).is_err());
    }

    #[test]
    fn configs_without_copy_keep_their_recorded_json() {
        // The seed JSON as recorded before `copy` existed. A stored version
        // is compared byte for byte, so it must not change.
        let recorded = [
            r#"{"id":"a-survivor-momentum","version":1,"parent":null,"family":"a","entry":[{"signal":"pool_age_minutes","op":"between","a":30,"b":1440},{"signal":"price_vs_sma30m","op":"gt","a":0},{"signal":"breakout_high1h","op":"gt","a":0},{"signal":"return1h","op":"between","a":1000,"b":8000},{"signal":"liquidity_change1h","op":"gt","a":0},{"signal":"liquidity_drawdown_from_peak","op":"lt","a":2000}],"position_share_bps":10000,"max_liquidity_share_bps":100,"take_profit_bps":15000,"stop_loss_bps":2000,"trailing_stop_bps":2500,"liquidity_drop_exit_bps":3000,"max_hold_secs":21600,"entry_slippage_bps":150,"exit_slippage_bps":800,"max_entries_per_day":4,"token_cooldown_secs":21600,"filters":{"min_liquidity_usd":"50000"}}"#,
            r#"{"id":"b-base-reclaim","version":1,"parent":null,"family":"b","entry":[{"signal":"pool_age_minutes","op":"between","a":360,"b":4320},{"signal":"drawdown_from_high","op":"gt","a":6000},{"signal":"range_width2h","op":"lt","a":3000},{"signal":"breakout_high2h","op":"gt","a":0},{"signal":"liquidity_change2h","op":"between","a":-1500,"b":1500}],"position_share_bps":10000,"max_liquidity_share_bps":100,"take_profit_bps":3500,"stop_loss_bps":1800,"trailing_stop_bps":null,"liquidity_drop_exit_bps":2500,"max_hold_secs":86400,"entry_slippage_bps":150,"exit_slippage_bps":800,"max_entries_per_day":2,"token_cooldown_secs":86400,"filters":{"min_liquidity_usd":"50000","min_pool_age_secs":21600}}"#,
            r#"{"id":"c-established-trend","version":1,"parent":null,"family":"c","entry":[{"signal":"pool_age_minutes","op":"gt","a":20160},{"signal":"price_vs_sma20d","op":"gt","a":0},{"signal":"breakout_high10d","op":"gt","a":0}],"position_share_bps":10000,"max_liquidity_share_bps":50,"take_profit_bps":100000,"stop_loss_bps":2500,"trailing_stop_bps":3000,"liquidity_drop_exit_bps":3000,"max_hold_secs":2592000,"entry_slippage_bps":100,"exit_slippage_bps":500,"max_entries_per_day":2,"token_cooldown_secs":604800,"filters":{"min_liquidity_usd":"250000","min_pool_age_secs":1209600}}"#,
        ];
        for (seed, json) in seeds().iter().zip(recorded) {
            assert_eq!(serde_json::to_string(seed).unwrap(), json);
            let parsed: StrategyConfig = serde_json::from_str(json).unwrap();
            assert_eq!(parsed.copy, None);
            assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
        }
    }

    fn copy_config() -> StrategyConfig {
        StrategyConfig {
            family: Family::Copy,
            entry: Vec::new(),
            copy: Some(CopyParams::default()),
            ..config()
        }
    }

    #[test]
    fn copy_params_stay_within_bounds_and_only_tighten() {
        let oob = |field| Err(ConfigError::OutOfBounds(OutOfBounds { field }));
        let defaults = CopyParams::default();
        assert_eq!(
            (
                defaults.max_chase_bps,
                defaults.max_signal_age_secs,
                defaults.decision_delay_ms,
                defaults.leader_exit_share_bps,
                defaults.min_leader_buy_lamports,
            ),
            (1_500, 120, 2_000, 5_000, 200_000_000)
        );
        assert!(copy_config().validate(&rules()).is_ok());
        // Every field is required; unknown fields fail.
        let json = serde_json::to_value(defaults).unwrap();
        assert_eq!(
            serde_json::from_value::<CopyParams>(json.clone()).unwrap(),
            defaults
        );
        for field in json.as_object().unwrap().keys() {
            let mut partial = json.clone();
            partial.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<CopyParams>(partial).is_err(),
                "{field}"
            );
        }
        let mut extra = json.clone();
        extra["max_chase"] = 1.into();
        assert!(serde_json::from_value::<CopyParams>(extra).is_err());

        type Mutation = fn(&mut CopyParams);
        // One step looser than each default is refused ...
        let looser: &[(Mutation, &str)] = &[
            (|p| p.max_chase_bps += 1, "max_chase_bps"),
            (|p| p.max_signal_age_secs += 1, "max_signal_age_secs"),
            (|p| p.decision_delay_ms -= 1, "decision_delay_ms"),
            (|p| p.leader_exit_share_bps += 1, "leader_exit_share_bps"),
            (
                |p| p.min_leader_buy_lamports -= 1,
                "min_leader_buy_lamports",
            ),
        ];
        // ... a tighter value inside the bounds is accepted ...
        let tighter: &[Mutation] = &[
            |p| p.max_chase_bps = 100,
            |p| p.max_signal_age_secs = 10,
            |p| p.decision_delay_ms = 30_000,
            |p| p.leader_exit_share_bps = 1_000,
            |p| p.min_leader_buy_lamports = 100_000_000_000,
        ];
        // ... and one beyond the tight end is refused.
        let too_tight: &[(Mutation, &str)] = &[
            (|p| p.max_chase_bps = 99, "max_chase_bps"),
            (|p| p.max_signal_age_secs = 9, "max_signal_age_secs"),
            (|p| p.decision_delay_ms = 30_001, "decision_delay_ms"),
            (|p| p.leader_exit_share_bps = 999, "leader_exit_share_bps"),
            (
                |p| p.min_leader_buy_lamports = 100_000_000_001,
                "min_leader_buy_lamports",
            ),
        ];
        let check = |mutate: &Mutation| {
            let mut c = copy_config();
            mutate(c.copy.as_mut().unwrap());
            c.validate(&rules()).map(|_| ())
        };
        for (mutate, field) in looser.iter().chain(too_tight) {
            assert_eq!(check(mutate), oob(field));
        }
        for mutate in tighter {
            assert_eq!(check(mutate), Ok(()));
        }

        // The block is required for copy and refused for every other family.
        let mut c = copy_config();
        c.copy = None;
        assert_eq!(c.validate(&rules()).map(|_| ()), oob("copy"));
        let mut c = config();
        c.copy = Some(CopyParams::default());
        assert_eq!(c.validate(&rules()).map(|_| ()), oob("copy"));
        // Copy entry conditions are optional confirmations from its own list.
        let mut c = copy_config();
        c.entry = vec![config().entry[1]];
        assert_eq!(
            c.validate(&rules()),
            Err(ConfigError::SignalNotAllowed {
                signal: SignalId::PriceVsSma30m,
                family: Family::Copy,
            })
        );
        // Its entries never come from the series, even with no conditions.
        let series = Series {
            pool_created_at: crate::testutil::t0(),
            points: Vec::new(),
        };
        assert!(!copy_config().entry_signal(&series, crate::testutil::t0()));
        assert!(StrategyConfig {
            family: Family::A,
            entry: Vec::new(),
            ..config()
        }
        .entry_signal(&series, crate::testutil::t0()));
        // The family serializes as `copy`.
        let json = serde_json::to_string(&copy_config()).unwrap();
        assert!(json.contains(r#""family":"copy""#), "{json}");
        assert_eq!(
            serde_json::from_str::<StrategyConfig>(&json).unwrap(),
            copy_config()
        );
    }

    #[test]
    fn copy_gate_raises_are_optional_bounded_and_only_raise() {
        let oob = |field| Err(ConfigError::OutOfBounds(OutOfBounds { field }));
        // Absent from the JSON of a config without them, and optional in it.
        let json = serde_json::to_value(CopyParams::default()).unwrap();
        assert!(json.get("min_leader_hold_secs").is_none());
        let mut raised = copy_config();
        let params = raised.copy.as_mut().unwrap();
        params.min_leader_hold_secs = Some(120);
        params.min_launch_age_secs = Some(600);
        let json = serde_json::to_string(&raised).unwrap();
        assert_eq!(
            serde_json::from_str::<StrategyConfig>(&json).unwrap(),
            raised
        );
        assert!(raised.validate(&rules()).is_ok());
        // Never below the code floors, never above a day.
        type Mutation = fn(&mut CopyParams);
        let out: &[(Mutation, &str)] = &[
            (
                |p| p.min_leader_hold_secs = Some(29),
                "min_leader_hold_secs",
            ),
            (
                |p| p.min_leader_hold_secs = Some(86_401),
                "min_leader_hold_secs",
            ),
            (|p| p.min_launch_age_secs = Some(59), "min_launch_age_secs"),
            (
                |p| p.min_launch_age_secs = Some(86_401),
                "min_launch_age_secs",
            ),
        ];
        for (mutate, field) in out {
            let mut c = copy_config();
            mutate(c.copy.as_mut().unwrap());
            assert_eq!(c.validate(&rules()).map(|_| ()), oob(field));
        }
        // They raise the profile's thresholds and never lower them.
        let profile = GateRules {
            min_leader_hold: Duration::seconds(90),
            min_launch_age: Duration::seconds(300),
        };
        let gates = raised.copy.unwrap().gates(profile);
        assert_eq!(gates.min_leader_hold, Duration::seconds(120));
        assert_eq!(gates.min_launch_age, Duration::seconds(600));
        let lower = CopyParams {
            min_leader_hold_secs: Some(60),
            min_launch_age_secs: Some(60),
            ..CopyParams::default()
        };
        assert_eq!(lower.gates(profile), profile);
        assert_eq!(CopyParams::default().gates(profile), profile);
    }

    #[test]
    fn validate_rejects_every_out_of_bounds_field() {
        type Mutation = fn(&mut StrategyConfig);
        let oob = |field| Err(ConfigError::OutOfBounds(OutOfBounds { field }));
        let cases: &[(Mutation, Result<(), ConfigError>)] = &[
            (|c| c.id = String::new(), Err(ConfigError::InvalidId)),
            (|c| c.id = "A-upper".to_owned(), Err(ConfigError::InvalidId)),
            (|c| c.id = "a_b".to_owned(), Err(ConfigError::InvalidId)),
            (|c| c.id = "a".repeat(33), Err(ConfigError::InvalidId)),
            (|c| c.version = 0, oob("version")),
            (|c| c.parent = Some(1), oob("parent")),
            (|c| c.entry.clear(), oob("entry")),
            (|c| c.entry = vec![c.entry[0]; 9], oob("entry")),
            (
                |c| c.entry[1].signal = SignalId::PriceVsSma20d,
                Err(ConfigError::SignalNotAllowed {
                    signal: SignalId::PriceVsSma20d,
                    family: Family::A,
                }),
            ),
            (
                |c| c.entry[1].b = Some(5),
                Err(ConfigError::InvalidCondition { index: 1 }),
            ),
            (
                |c| c.entry[0].b = None,
                Err(ConfigError::InvalidCondition { index: 0 }),
            ),
            (
                |c| c.entry[0].a = 10_000,
                Err(ConfigError::InvalidCondition { index: 0 }),
            ),
            (
                |c| c.entry[5].a = 10_001,
                Err(ConfigError::InvalidCondition { index: 5 }),
            ),
            (|c| c.position_share_bps = 0, oob("position_share_bps")),
            (
                |c| c.max_liquidity_share_bps = 201,
                oob("max_liquidity_share_bps"),
            ),
            (|c| c.take_profit_bps = 99, oob("take_profit_bps")),
            (|c| c.stop_loss_bps = 9_001, oob("stop_loss_bps")),
            (|c| c.trailing_stop_bps = Some(99), oob("trailing_stop_bps")),
            (
                |c| c.liquidity_drop_exit_bps = 0,
                oob("liquidity_drop_exit_bps"),
            ),
            // Inside the code bound, outside family A's 15 min .. 24 h.
            (|c| c.max_hold_secs = 60, oob("max_hold_secs")),
            (|c| c.max_hold_secs = 2 * 86_400, oob("max_hold_secs")),
            (|c| c.max_hold_secs = u64::MAX, oob("max_hold_secs")),
            (|c| c.entry_slippage_bps = 1_001, oob("entry_slippage_bps")),
            (|c| c.exit_slippage_bps = 0, oob("exit_slippage_bps")),
            (|c| c.max_entries_per_day = 0, oob("max_entries_per_day")),
            (|c| c.max_entries_per_day = 7, oob("max_entries_per_day")),
            (|c| c.token_cooldown_secs = 0, oob("token_cooldown_secs")),
            (
                |c| c.token_cooldown_secs = 31 * 86_400,
                oob("token_cooldown_secs"),
            ),
        ];
        for (mutate, expected) in cases {
            let mut c = config();
            mutate(&mut c);
            let before = c.clone();
            assert_eq!(c.validate(&rules()).map(|_| ()), *expected, "{c:?}");
            assert_eq!(c, before, "validate never changes the config");
        }
    }

    #[test]
    fn random_configs_are_rejected_unless_inside_bounds() {
        // Fuzz single fields far beyond their bounds; anything accepted must
        // be inside every bound, and nothing is ever rewritten.
        let mut rng = Rng::new(17);
        for _ in 0..2_000 {
            let mut c = config();
            let v = rng.next();
            match rng.below(6) {
                0 => c.position_share_bps = v as u32 % 20_000,
                1 => c.stop_loss_bps = v as u32 % 20_000,
                2 => c.trailing_stop_bps = Some(v as u32 % 20_000),
                3 => c.max_hold_secs = v % (40 * 86_400),
                4 => c.max_entries_per_day = v as u32 % 40,
                _ => c.entry[3].a = (v % 2_000_000) as i64 - 1_000_000,
            }
            let before = c.clone();
            if c.validate(&rules()).is_ok() {
                assert!((1..=10_000).contains(&c.position_share_bps));
                assert!((100..=9_000).contains(&c.stop_loss_bps));
                assert!(c
                    .trailing_stop_bps
                    .is_some_and(|t| (100..=9_000).contains(&t)));
                assert!((15 * 60..=86_400).contains(&c.max_hold_secs));
                assert!((1..=6).contains(&c.max_entries_per_day));
                assert!(c.entry[3].a >= -10_000 && c.entry[3].a <= c.entry[3].b.unwrap());
            }
            assert_eq!(c, before);
        }
    }

    #[test]
    fn filter_overrides_only_tighten() {
        let base = rules();
        type Mutation = fn(&mut FilterOverrides);
        let loosen: &[(Mutation, &str)] = &[
            (
                |f| f.min_liquidity_usd = Some(d("49999")),
                "min_liquidity_usd",
            ),
            (|f| f.min_pool_age_secs = Some(0), "min_pool_age"),
            (
                |f| f.max_top_holders_share = Some(d("0.31")),
                "max_top_holders_share",
            ),
            (
                |f| f.max_sell_impact_bps = Some(u32::MAX),
                "max_sell_impact_bps",
            ),
        ];
        for (mutate, field) in loosen {
            let mut c = config();
            c.filters = FilterOverrides::default();
            mutate(&mut c.filters);
            assert_eq!(
                c.validate(&base),
                Err(ConfigError::Loosening(Loosening { field }))
            );
        }
        let mut c = config();
        c.filters = FilterOverrides::default();
        assert_eq!(c.validate(&base), Ok(base.clone()));
        c.filters.max_sell_impact_bps = Some(1);
        c.filters.min_pool_age_secs = Some(u64::MAX);
        let tight = c.validate(&base).unwrap();
        assert_eq!(tight.max_sell_impact_bps, 1);
        assert_eq!(tight.min_pool_age, Duration::MAX);
    }

    #[test]
    fn open_risk_is_what_the_equity_can_still_lose() {
        let costs = costs(); // 0.011 USD per attempt
        let a = seeds()[0].clone(); // stop 20% + exit slippage 8%
        let risk = |stop, value: Option<&str>| {
            open_risk(stop, d("20"), value.map(d), Some(d("0")), &costs)
        };
        // Bought for 20, worth 20: 20 x 28% plus the exit fees.
        assert_eq!(risk(Some(&a), Some("20")), Some(d("5.611")));
        // A gain above the cost is at risk as well; a loss already counts.
        assert_eq!(risk(Some(&a), Some("30")), Some(d("15.611")));
        assert_eq!(risk(Some(&a), Some("16")), Some(d("1.611")));
        assert_eq!(risk(Some(&a), Some("10")), Some(d("0")));
        // Without a stop the whole remaining value counts, at least the cost.
        assert_eq!(risk(None, Some("30")), Some(d("30.011")));
        assert_eq!(risk(None, Some("16")), Some(d("20.011")));
        assert_eq!(risk(None, Some("0")), Some(d("20.011")));
        // Without a price it counts as if worth its cost or its peak, if
        // higher; with no peak, its cost.
        assert_eq!(risk(Some(&a), None), Some(d("5.611")));
        assert_eq!(risk(None, None), Some(d("20.011")));
        let unpriced = |peak: Option<&str>| open_risk(Some(&a), d("20"), None, peak.map(d), &costs);
        assert_eq!(unpriced(Some("16")), Some(d("5.611")));
        assert_eq!(unpriced(Some("30")), Some(d("15.611")));
        assert_eq!(unpriced(None), Some(d("5.611")));
        // A price beats the peak.
        assert_eq!(
            open_risk(Some(&a), d("20"), Some(d("16")), Some(d("30")), &costs),
            Some(d("1.611"))
        );
        // The loss of a new entry is the per-trade model.
        assert_eq!(loss_at_stop(Some(&a), d("20"), &costs), Some(d("5.611")));
        assert_eq!(loss_at_stop(None, d("20"), &costs), Some(d("20.011")));
    }

    #[test]
    fn entries_fit_what_the_open_positions_leave_of_the_total_risk() {
        let costs = costs(); // 0.011 USD per attempt
        let a = seeds()[0].clone(); // stop 20% + exit slippage 8%
        let capped =
            |size, open, bps| a.total_risk_capped_size(d(size), &costs, d("100"), d(open), bps);
        // 30% of 100 is 30; nothing open: unchanged.
        assert_eq!(capped("20", "0", 3_000), Some(d("20")));
        // 10 at risk leaves 20: (20 - 0.011 x 1.28) / 0.28 = 71.378.
        assert_eq!(capped("100", "10", 3_000), Some(d("71.37")));
        let left = loss_at_stop(Some(&a), d("71.37") + d("0.011"), &costs).unwrap();
        assert!(left <= d("20"), "{left}");
        // The share can only go down from the code cap of 30%.
        assert_eq!(capped("100", "10", 5_000), Some(d("71.37")));
        assert_eq!(capped("100", "10", 2_000), Some(d("35.66")));
        // Full, over full, or only the fees left: no entry.
        assert_eq!(capped("20", "30", 3_000), None);
        assert_eq!(capped("20", "45", 3_000), None);
        assert_eq!(capped("20", "29.99", 3_000), None);
        // No equity: no entry.
        assert_eq!(
            a.total_risk_capped_size(d("20"), &costs, d("0"), d("0"), 3_000),
            None
        );
    }

    #[test]
    fn entries_risk_at_most_the_share_of_equity_at_their_stop() {
        let costs = costs(); // 0.011 USD per attempt
        let mut a = seeds()[0].clone(); // stop 20% + exit slippage 8%
        let capped = |c: &StrategyConfig, size, equity, bps| {
            c.risk_capped_size(d(size), &costs, d(equity), bps)
        };
        // 10% of 100 is 10; 20 x 28% plus fees is about 5.6: unchanged.
        assert_eq!(capped(&a, "20", "100", 1_000), Some(d("20")));
        // 10% of 50 is 5: (5 - 0.011 x 1.28) / 0.28 = 17.807.
        assert_eq!(capped(&a, "20", "50", 1_000), Some(d("17.80")));
        // The share can only go down from the code cap of 10%.
        assert_eq!(capped(&a, "20", "50", 5_000), Some(d("17.80")));
        assert_eq!(capped(&a, "20", "50", 500), Some(d("8.87")));
        // No equity left, or not enough for the fees: no entry.
        assert_eq!(capped(&a, "20", "0", 1_000), None);
        assert_eq!(capped(&a, "20", "-5", 1_000), None);
        assert_eq!(capped(&a, "20", "0.1", 1_000), None);
        // Stop plus slippage at or beyond 100%, or no stop: the whole cost
        // is at risk.
        a.stop_loss_bps = 9_000;
        a.exit_slippage_bps = 5_000;
        assert_eq!(capped(&a, "20", "100", 1_000), Some(d("9.97")));
        a.stop_loss_bps = 0;
        a.exit_slippage_bps = 1;
        assert_eq!(capped(&a, "20", "100", 1_000), Some(d("9.97")));
        // Whatever the numbers, the risk stays within the cap.
        let mut rng = Rng::new(11);
        for _ in 0..500 {
            let mut c = seeds()[rng.below(3) as usize].clone();
            c.stop_loss_bps = 100 + rng.below(8_901) as u32;
            c.exit_slippage_bps = 1 + rng.below(5_000) as u32;
            let size = Decimal::new(rng.below(1_000_000) as i64 + 1, 2);
            let equity = Decimal::new(rng.below(10_000_000) as i64, 2);
            let Some(cut) = c.risk_capped_size(size, &costs, equity, 1_000) else {
                continue;
            };
            let loss = Decimal::from((c.stop_loss_bps + c.exit_slippage_bps).min(10_000))
                / Decimal::from(10_000);
            let risk = (cut + d("0.011")) * loss + d("0.011");
            assert!(
                cut <= size && risk <= equity / Decimal::TEN,
                "{c:?} {size} {equity}"
            );
        }
    }

    #[test]
    fn trend_needs_activity_price_and_liquidity_conditions() {
        use SignalId::*;
        let seed = trend_seed();
        let tight = seed.validate(&rules()).expect("trend seed validates");
        assert_eq!(rules().tighten(tight.clone()), Ok(tight));
        let json = serde_json::to_string(&seed).unwrap();
        assert!(json.contains(r#""family":"trend""#), "{json}");
        assert_eq!(serde_json::from_str::<StrategyConfig>(&json).unwrap(), seed);

        let without = |signals: &[SignalId]| {
            let mut c = trend_seed();
            c.entry.retain(|e| !signals.contains(&e.signal));
            c.validate(&rules()).map(|_| ())
        };
        let missing = Err(ConfigError::MissingSignal {
            family: Family::Trend,
        });
        // Activity alone, or without liquidity or price, is refused.
        assert_eq!(without(&[Return1h]), missing);
        assert_eq!(
            without(&[LiquidityChange1h, LiquidityDrawdownFromPeak]),
            missing
        );
        assert_eq!(
            without(&[VolumeAccel1h, VolumeToLiquidity1h, BuyRatio1h]),
            missing
        );
        // One of each group is enough.
        assert_eq!(
            without(&[VolumeAccel1h, BuyRatio1h, LiquidityChange1h]),
            Ok(())
        );
        // Bounds as for the other families.
        let mut c = trend_seed();
        c.max_hold_secs = 2 * 86_400;
        assert_eq!(
            c.validate(&rules()),
            Err(ConfigError::OutOfBounds(OutOfBounds {
                field: "max_hold_secs"
            }))
        );
        let mut c = trend_seed();
        c.entry[3].b = Some(10_001);
        assert_eq!(
            c.validate(&rules()),
            Err(ConfigError::InvalidCondition { index: 3 })
        );
        let mut c = trend_seed();
        c.filters.min_liquidity_usd = Some(d("1"));
        assert!(matches!(
            c.validate(&rules()),
            Err(ConfigError::Loosening(_))
        ));

        // No other family may use the activity signals.
        for seed in seeds() {
            for signal in [VolumeAccel1h, BuyRatio1h, TxnsAccel1h, VolumeToLiquidity1h] {
                let mut c = seed.clone();
                c.entry[0] = Condition {
                    signal,
                    op: Op::Gt,
                    a: 0,
                    b: None,
                };
                assert_eq!(
                    c.validate(&rules()),
                    Err(ConfigError::SignalNotAllowed {
                        signal,
                        family: seed.family,
                    })
                );
            }
        }
    }
}
