//! Copy trading: which wallets are worth following, and when to stop.
//!
//! Pure code on data the caller supplies; nothing here reads the chain or
//! the clock. A wallet's swaps over the last [`WINDOW`] become round trips
//! per mint ([`round_trips`]), and [`evaluate`] runs them through gates that
//! catch the records copying cannot reproduce: snipers, bots, insiders, wash
//! traders, scalpers too fast to follow and one-lucky-trade wallets. A wallet
//! that passes gets a score; it is then shadowed on probation
//! ([`probation`]), and a followed wallet is dropped by [`drop_reason`] and
//! [`clustered`]. Code decides all of it; a review may drop or pause a
//! wallet, never follow one.
//!
//! Every threshold is a named constant here. The profile can only raise the
//! hold and launch-age floors ([`GateRules`]). Amounts are integer lamports;
//! copy-trade P&L is USD as in [`crate::paper`]. Ratios compare integers, so
//! a gate never rounds a wallet in.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;
use time::{Date, Duration, OffsetDateTime};

use crate::config::copy_bounds;

/// Code floor of [`GateRules::min_leader_hold`], in seconds.
pub const MIN_LEADER_HOLD_SECS: u64 = 30;
/// Code floor of [`GateRules::min_launch_age`], in seconds.
pub const MIN_LAUNCH_AGE_SECS: u64 = 60;

/// Swaps older than this are not scored.
pub const WINDOW: Duration = Duration::days(30);
/// The last part of the window: out of sample. The rest is in sample.
pub const OUT_OF_SAMPLE: Duration = Duration::days(10);

/// Sample size.
pub const MIN_ROUND_TRIPS: usize = 20;
pub const MIN_MINTS: usize = 10;
pub const MIN_ACTIVE_DAYS: usize = 7;
/// Most round trips held shorter than the minimum hold.
pub const MAX_SHORT_HOLDS_BPS: u32 = 1_000;
/// Most buys within the minimum launch age, or in the creation slot.
pub const MAX_LAUNCH_BUYS_BPS: u32 = 1_000;
/// Most swaps that are half of a same-slot buy and sell of one mint.
pub const MAX_SAME_SLOT_BPS: u32 = 100;
/// Most swaps on any UTC day.
pub const MAX_SWAPS_PER_DAY: usize = 200;
/// Most swaps in mints the wallet created or was sent before buying.
pub const MAX_INSIDER_BPS: u32 = 500;
/// Most round trips whose gross P&L is smaller than their fees.
pub const MAX_WASH_TRIPS_BPS: u32 = 2_000;
/// Most volume per unit of net P&L.
pub const MAX_VOLUME_TO_NET: u128 = 50;
/// Least profit factor, in tenths (1.3).
pub const MIN_PROFIT_FACTOR_TENTHS: u128 = 13;
/// Largest share of the gross profit one round trip may bring.
pub const MAX_BEST_TRADE_BPS: u32 = 5_000;
/// Fewest round trips out of sample.
pub const MIN_OUT_OF_SAMPLE_TRIPS: usize = 5;
/// Schema 0026 bounds for returns and lateness in basis points.
pub const MIN_STORED_BPS: i64 = -10_000;
pub const MAX_STORED_BPS: i64 = 100_000_000;

/// Probation.
pub const MIN_SHADOW_SIGNALS: usize = 10;
pub const MAX_MEDIAN_LATENESS_BPS: i64 = 800;

/// Drops.
pub const DRAWDOWN_POSITIONS: Decimal = Decimal::TWO;
pub const MAX_LOSING_STREAK: usize = 5;
pub const MAX_RUGGED_MINTS: usize = 2;
/// A leader sale this soon after our copy filled is a front run ...
pub const FRONT_RUN_WINDOW: Duration = Duration::seconds(60);
/// ... and this many front runs drop the wallet.
pub const MAX_FRONT_RUNS: usize = 3;
/// The too-fast check looks at the leader's last week.
pub const TOO_FAST_WINDOW: Duration = Duration::days(7);
pub const DORMANT_AFTER: Duration = Duration::days(14);
pub const INACTIVE_AFTER: Duration = Duration::days(30);
/// Same-slot buys of one mint that make two wallets one cluster.
pub const MIN_CLUSTER_HITS: usize = 3;

/// Swaps above these are hostile data and skipped: no Solana amount is this
/// large, and below them no sum or product here can overflow.
const MAX_LAMPORTS: u128 = 1_000_000_000_000_000_000;
const MAX_TOKENS: u128 = u64::MAX as u128;
/// A position at most this share of what the round trip bought is closed.
const DUST_BPS: u128 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

/// One swap of a wallet. The market-data swap parser depends on this crate,
/// so the caller converts its events into this; the quote is in lamports
/// (other quotes converted or left out by the caller). Swaps of one slot
/// must come in transaction order: [`round_trips`] keeps their input order
/// within a slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swap {
    pub mint: String,
    pub side: Side,
    pub slot: u64,
    pub at: OffsetDateTime,
    /// Raw units of `mint`, bought or sold.
    pub token_amount: u128,
    /// Lamports paid or received, the transaction fee excluded.
    pub lamports: u128,
    /// The transaction fee, priority fee included.
    pub fee_lamports: u64,
}

/// One position of a wallet in one mint, from flat back to flat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundTrip {
    pub mint: String,
    pub opened_at: OffsetDateTime,
    pub closed_at: OffsetDateTime,
    /// The shortest hold of the trip's buy-and-sell cycles. A cycle runs
    /// from a buy (the last one before its exit) to the first sale that
    /// leaves at most what a copier with the tightest allowed leader-exit
    /// share ([`copy_bounds::LEADER_EXIT_SHARE_BPS`]) would still hold of
    /// the position right after that buy; a later buy starts a new cycle.
    /// So kept tokens, an early small buy, quick cycles around a held bag
    /// and a fast partial dump all show. Never negative.
    pub hold: Duration,
    pub cost_lamports: u128,
    pub proceeds_lamports: u128,
    pub fees_lamports: u128,
}

impl RoundTrip {
    /// Proceeds minus cost, fees excluded.
    pub fn gross_pnl(&self) -> i128 {
        self.proceeds_lamports as i128 - self.cost_lamports as i128
    }

    pub fn net_pnl(&self) -> i128 {
        self.gross_pnl() - self.fees_lamports as i128
    }

    /// Net P&L on cost, rounded toward zero and held within the schema
    /// bounds (fees can make a total loss lose more than 100%). `None` for a
    /// free position.
    pub fn return_bps(&self) -> Option<i64> {
        let cost = self.cost_lamports as i128;
        if cost == 0 {
            return None;
        }
        let bps = self.net_pnl() * 10_000 / cost;
        Some(bps.clamp(MIN_STORED_BPS.into(), MAX_STORED_BPS.into()) as i64)
    }
}

/// Round trips per mint, in closing order. Swaps are taken in slot order;
/// within a slot the caller must pass them in transaction order, which is
/// kept. A trip opens with a buy while flat and
/// closes when what is left is dust (at most 1% of what it bought); its
/// [`RoundTrip::hold`] ends at the exit. A sell without an open trip (tokens
/// from before the window or a transfer) is ignored, and so is the part of
/// a sell above what the trip holds. Hostile amounts are skipped.
pub fn round_trips(swaps: &[Swap]) -> Vec<RoundTrip> {
    struct Open {
        trip: RoundTrip,
        held: u128,
        bought: u128,
        /// The current cycle: its last buy and what was held right after.
        last_buy_at: OffsetDateTime,
        cycle_base: u128,
        exited: bool,
        shortest: Option<Duration>,
    }
    let exit_keep_bps = 10_000 - u128::from(copy_bounds::LEADER_EXIT_SHARE_BPS.0);
    let mut ordered: Vec<&Swap> = swaps
        .iter()
        .filter(|s| {
            (1..=MAX_TOKENS).contains(&s.token_amount)
                && s.lamports <= MAX_LAMPORTS
                && u128::from(s.fee_lamports) <= MAX_LAMPORTS
        })
        .collect();
    ordered.sort_by_key(|s| s.slot);
    let mut open: BTreeMap<&str, Open> = BTreeMap::new();
    let mut closed = Vec::new();
    for s in ordered {
        let fee = u128::from(s.fee_lamports);
        match s.side {
            Side::Buy => {
                let o = open.entry(&s.mint).or_insert_with(|| Open {
                    trip: RoundTrip {
                        mint: s.mint.clone(),
                        opened_at: s.at,
                        closed_at: s.at,
                        hold: Duration::ZERO,
                        cost_lamports: 0,
                        proceeds_lamports: 0,
                        fees_lamports: 0,
                    },
                    held: 0,
                    bought: 0,
                    last_buy_at: s.at,
                    cycle_base: 0,
                    exited: false,
                    shortest: None,
                });
                o.held += s.token_amount;
                o.last_buy_at = s.at;
                o.cycle_base = o.held;
                o.exited = false;
                o.bought += s.token_amount;
                o.trip.cost_lamports += s.lamports;
                o.trip.fees_lamports += fee;
            }
            Side::Sell => {
                let Some(o) = open.get_mut(s.mint.as_str()) else {
                    continue;
                };
                let sold = s.token_amount.min(o.held);
                o.held -= sold;
                o.trip.proceeds_lamports += s.lamports * sold / s.token_amount;
                o.trip.fees_lamports += fee;
                let cycle = (s.at - o.last_buy_at).max(Duration::ZERO);
                if !o.exited && o.held * 10_000 <= o.cycle_base * exit_keep_bps {
                    o.exited = true;
                    o.shortest = Some(o.shortest.map_or(cycle, |h| h.min(cycle)));
                }
                if o.held * 10_000 <= o.bought * DUST_BPS {
                    let done = open.remove(s.mint.as_str()).expect("open trip");
                    closed.push(RoundTrip {
                        closed_at: s.at,
                        hold: done.shortest.unwrap_or(cycle),
                        ..done.trip
                    });
                }
            }
        }
    }
    closed
}

/// When a mint, or its first pool, was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Launch {
    pub at: OffsetDateTime,
    pub slot: u64,
}

/// Everything the gates read about one wallet.
#[derive(Debug, Clone, Copy)]
pub struct History<'a> {
    /// Each swap once (the caller dedups by signature).
    pub swaps: &'a [Swap],
    /// Per traded mint. A buy of a mint missing here counts as a launch buy:
    /// unknown fails closed.
    pub launches: &'a BTreeMap<String, Launch>,
    /// Mints this wallet created.
    pub created: &'a BTreeSet<String>,
    /// Tokens the wallet received by plain transfer: mint and time.
    pub transfers_in: &'a [(String, OffsetDateTime)],
}

/// The profile's gate thresholds. [`evaluate`] never goes below the code
/// floors, even for rules that skipped validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateRules {
    pub min_leader_hold: Duration,
    pub min_launch_age: Duration,
}

impl Default for GateRules {
    fn default() -> Self {
        Self {
            min_leader_hold: Duration::seconds(MIN_LEADER_HOLD_SECS as i64),
            min_launch_age: Duration::seconds(MIN_LAUNCH_AGE_SECS as i64),
        }
    }
}

impl GateRules {
    fn floored(self) -> Self {
        let floor = Self::default();
        Self {
            min_leader_hold: self.min_leader_hold.max(floor.min_leader_hold),
            min_launch_age: self.min_launch_age.max(floor.min_launch_age),
        }
    }
}

/// The first gate a wallet failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    SampleTooSmall,
    HoldTooShort,
    LaunchSniper,
    Bot,
    Insider,
    WashTrading,
    NotProfitable,
}

/// A wallet's numbers over the window, whatever the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stats {
    pub round_trips: usize,
    pub mints: usize,
    pub active_days: usize,
    pub median_hold_secs: Option<i64>,
    pub median_return_bps: Option<i64>,
    pub net_pnl_lamports: i128,
    /// Gross profit over gross loss; `None` without a loss.
    pub profit_factor: Option<Decimal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub stats: Stats,
    /// The score (out-of-sample median return in bps × √n), or the first
    /// gate failed.
    pub verdict: Result<Decimal, Reject>,
}

/// `count / total <= bps / 10 000`, in integers.
fn share_at_most(count: usize, total: usize, bps: u32) -> bool {
    count as u128 * 10_000 <= total as u128 * u128::from(bps)
}

/// The middle value, or the mean of the two middle values rounded toward
/// zero.
fn median(mut values: Vec<i64>) -> Option<i64> {
    values.sort_unstable();
    let n = values.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(values[n / 2]),
        _ => Some(((i128::from(values[n / 2 - 1]) + i128::from(values[n / 2])) / 2) as i64),
    }
}

/// √n to 6 decimals, rounded down.
fn sqrt(n: usize) -> Decimal {
    let scaled = n as u128 * 1_000_000_000_000;
    let (mut x, mut y) = (scaled, scaled.div_ceil(2));
    while y < x {
        x = y;
        y = (x + scaled / x) / 2;
    }
    Decimal::from_i128_with_scale(x as i128, 6)
}

fn day(at: OffsetDateTime) -> Date {
    at.to_offset(time::UtcOffset::UTC).date()
}

/// Run the gates over the wallet's swaps in `(now - WINDOW, now]`.
pub fn evaluate(history: &History, rules: GateRules, now: OffsetDateTime) -> Evaluation {
    let rules = rules.floored();
    let swaps: Vec<Swap> = history
        .swaps
        .iter()
        .filter(|s| s.at > now - WINDOW && s.at <= now)
        .cloned()
        .collect();
    let trips = round_trips(&swaps);
    let holds: Vec<i64> = trips.iter().map(|t| t.hold.whole_seconds()).collect();
    let returns: Vec<i64> = trips.iter().filter_map(RoundTrip::return_bps).collect();
    let (profit, loss) = profit_and_loss(&trips);
    let stats = Stats {
        round_trips: trips.len(),
        mints: trips.iter().map(|t| &t.mint).collect::<BTreeSet<_>>().len(),
        active_days: swaps
            .iter()
            .map(|s| day(s.at))
            .collect::<BTreeSet<_>>()
            .len(),
        median_hold_secs: median(holds),
        median_return_bps: median(returns),
        net_pnl_lamports: profit - loss,
        profit_factor: (loss > 0).then(|| Decimal::from(profit) / Decimal::from(loss)),
    };
    let verdict = gates(history, &swaps, &trips, &stats, rules, now);
    Evaluation { stats, verdict }
}

fn gates(
    history: &History,
    swaps: &[Swap],
    trips: &[RoundTrip],
    stats: &Stats,
    rules: GateRules,
    now: OffsetDateTime,
) -> Result<Decimal, Reject> {
    let n = trips.len();
    if n < MIN_ROUND_TRIPS || stats.mints < MIN_MINTS || stats.active_days < MIN_ACTIVE_DAYS {
        return Err(Reject::SampleTooSmall);
    }

    let short = trips
        .iter()
        .filter(|t| t.hold < rules.min_leader_hold)
        .count();
    if stats.median_hold_secs < Some(rules.min_leader_hold.whole_seconds())
        || !share_at_most(short, n, MAX_SHORT_HOLDS_BPS)
    {
        return Err(Reject::HoldTooShort);
    }

    let buys: Vec<&Swap> = swaps.iter().filter(|s| s.side == Side::Buy).collect();
    let launch_buys = buys
        .iter()
        .filter(|s| match history.launches.get(&s.mint) {
            Some(l) => s.slot <= l.slot || s.at < l.at + rules.min_launch_age,
            None => true,
        })
        .count();
    if !share_at_most(launch_buys, buys.len(), MAX_LAUNCH_BUYS_BPS) {
        return Err(Reject::LaunchSniper);
    }

    let mut slots: BTreeMap<(&str, u64), (usize, bool, bool)> = BTreeMap::new();
    let mut per_day: BTreeMap<Date, usize> = BTreeMap::new();
    for s in swaps {
        let (count, bought, sold) = slots.entry((&s.mint, s.slot)).or_default();
        *count += 1;
        *bought |= s.side == Side::Buy;
        *sold |= s.side == Side::Sell;
        *per_day.entry(day(s.at)).or_default() += 1;
    }
    let same_slot: usize = slots
        .values()
        .filter(|(_, bought, sold)| *bought && *sold)
        .map(|(count, _, _)| count)
        .sum();
    if !share_at_most(same_slot, swaps.len(), MAX_SAME_SLOT_BPS)
        || per_day.values().any(|count| *count > MAX_SWAPS_PER_DAY)
    {
        return Err(Reject::Bot);
    }

    let first_buy = |mint: &str| buys.iter().find(|s| s.mint == mint).map(|s| s.at);
    let insider_mints: BTreeSet<&str> = history
        .created
        .iter()
        .map(String::as_str)
        .chain(
            history
                .transfers_in
                .iter()
                .filter(|(mint, at)| first_buy(mint).is_none_or(|first| *at < first))
                .map(|(mint, _)| mint.as_str()),
        )
        .collect();
    let insider = swaps
        .iter()
        .filter(|s| insider_mints.contains(s.mint.as_str()))
        .count();
    if !share_at_most(insider, swaps.len(), MAX_INSIDER_BPS) {
        return Err(Reject::Insider);
    }

    let wash = trips
        .iter()
        .filter(|t| t.gross_pnl().unsigned_abs() < t.fees_lamports)
        .count();
    let volume: u128 = trips
        .iter()
        .map(|t| t.cost_lamports + t.proceeds_lamports)
        .sum();
    let net = stats.net_pnl_lamports.unsigned_abs();
    if !share_at_most(wash, n, MAX_WASH_TRIPS_BPS) || net == 0 || volume > net * MAX_VOLUME_TO_NET {
        return Err(Reject::WashTrading);
    }

    let split = now - OUT_OF_SAMPLE;
    let (in_sample, out_of_sample): (Vec<&RoundTrip>, Vec<&RoundTrip>) =
        trips.iter().partition(|t| t.closed_at < split);
    let net_of = |trips: &[&RoundTrip]| trips.iter().map(|t| t.net_pnl()).sum::<i128>();
    let (profit, loss) = profit_and_loss(trips);
    let best = trips.iter().map(RoundTrip::net_pnl).max().unwrap_or(0);
    if net_of(&in_sample) <= 0
        || net_of(&out_of_sample) <= 0
        || (profit as u128) * 10 < (loss as u128) * MIN_PROFIT_FACTOR_TENTHS
        || !share_at_most_i(best, profit, MAX_BEST_TRADE_BPS)
    {
        return Err(Reject::NotProfitable);
    }

    let oos_returns: Vec<i64> = out_of_sample
        .iter()
        .filter_map(|t| t.return_bps())
        .collect();
    let n_oos = oos_returns.len();
    match median(oos_returns) {
        Some(median) if n_oos >= MIN_OUT_OF_SAMPLE_TRIPS && median > 0 => {
            Ok(Decimal::from(median) * sqrt(n_oos))
        }
        _ => Err(Reject::NotProfitable),
    }
}

/// The sum of the winning and of the losing round trips' net P&L, both as
/// positive numbers.
fn profit_and_loss(trips: &[RoundTrip]) -> (i128, i128) {
    trips
        .iter()
        .map(RoundTrip::net_pnl)
        .fold((0, 0), |(profit, loss), net| {
            (profit + net.max(0), loss - net.min(0))
        })
}

/// `part / whole <= bps / 10 000` for lamport sums.
fn share_at_most_i(part: i128, whole: i128, bps: u32) -> bool {
    part * 10_000 <= whole * i128::from(bps)
}

/// One shadow signal of a wallet on probation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowSignal {
    /// What copying it would have returned, net of our costs.
    pub copy_return_bps: i64,
    /// Our price against the leader's ([`crate::paper::lateness_bps`]).
    pub lateness_bps: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probation {
    /// Fewer than [`MIN_SHADOW_SIGNALS`] signals so far.
    Pending,
    /// Copying works: follow the wallet.
    Follow,
    /// Copying does not work. Not a 0026 drop reason: the caller keeps the
    /// wallet out of `followed`.
    Fail,
}

pub fn probation(signals: &[ShadowSignal]) -> Probation {
    if signals.len() < MIN_SHADOW_SIGNALS {
        return Probation::Pending;
    }
    let returns = median(signals.iter().map(|s| s.copy_return_bps).collect());
    let lateness = median(signals.iter().map(|s| s.lateness_bps).collect());
    if returns > Some(0) && lateness <= Some(MAX_MEDIAN_LATENESS_BPS) {
        Probation::Follow
    } else {
        Probation::Fail
    }
}

/// Where a wallet came from (0026 `source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletSource {
    Owner,
    Discovered,
}

impl WalletSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Discovered => "discovered",
        }
    }
}

/// A wallet's state (0026 `status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletStatus {
    Candidate,
    Probation,
    Followed,
    Dropped,
}

impl WalletStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Probation => "probation",
            Self::Followed => "followed",
            Self::Dropped => "dropped",
        }
    }
}

/// Why a wallet was dropped (0026 `drop_reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// Copies of it lost [`DRAWDOWN_POSITIONS`] × the max position from peak.
    Drawdown,
    /// [`MAX_LOSING_STREAK`] losing copies in a row.
    LosingStreak,
    /// Copies of it were rug-exited in [`MAX_RUGGED_MINTS`] mints.
    RugExposure,
    /// It sold soon after our copies filled, [`MAX_FRONT_RUNS`] times.
    FrontRunsCopiers,
    /// Its last week's median hold is under the minimum.
    TooFast,
    /// No swap for [`INACTIVE_AFTER`].
    Inactive,
    /// It buys in the same slots as a better wallet ([`clustered`]).
    Clustered,
    /// Dropped by the daily review; never set by this module.
    ClaudeReview,
}

impl DropReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drawdown => "drawdown",
            Self::LosingStreak => "losing_streak",
            Self::RugExposure => "rug_exposure",
            Self::FrontRunsCopiers => "front_runs_copiers",
            Self::TooFast => "too_fast",
            Self::Inactive => "inactive",
            Self::Clustered => "clustered",
            Self::ClaudeReview => "claude_review",
        }
    }
}

/// One closed paper copy of a wallet's buy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyTrade {
    pub mint: String,
    pub filled_at: OffsetDateTime,
    pub net_pnl_usd: Decimal,
    /// It ended in a rug exit.
    pub rug_exit: bool,
    /// The leader's first sale of the mint after our fill, if any.
    pub leader_sold_at: Option<OffsetDateTime>,
}

/// How recently a wallet swapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Active,
    /// Quiet for [`DORMANT_AFTER`]: poll it less.
    Dormant,
    /// Quiet for [`INACTIVE_AFTER`], or never seen: drop it.
    Inactive,
}

pub fn activity(last_swap_at: Option<OffsetDateTime>, now: OffsetDateTime) -> Activity {
    match last_swap_at.map(|at| now - at) {
        Some(quiet) if quiet < DORMANT_AFTER => Activity::Active,
        Some(quiet) if quiet < INACTIVE_AFTER => Activity::Dormant,
        _ => Activity::Inactive,
    }
}

/// What the drop rules read about a followed (or probation) wallet.
#[derive(Debug, Clone, Copy)]
pub struct FollowRecord<'a> {
    /// Its closed copies since it was followed, oldest first.
    pub copies: &'a [CopyTrade],
    /// The leader's own round trips ([`round_trips`]).
    pub leader_trips: &'a [RoundTrip],
    pub last_swap_at: Option<OffsetDateTime>,
}

/// The first drop rule a wallet hits, or `None` to keep it. [`clustered`]
/// is checked across wallets.
pub fn drop_reason(
    record: &FollowRecord,
    max_position_usd: Decimal,
    rules: GateRules,
    now: OffsetDateTime,
) -> Option<DropReason> {
    let rules = rules.floored();
    let (mut total, mut peak, mut worst) = (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
    let (mut streak, mut longest) = (0, 0);
    for copy in record.copies {
        // Our own ledger's numbers, but saturate rather than panic.
        total = total.saturating_add(copy.net_pnl_usd);
        peak = peak.max(total);
        worst = worst.min(total.saturating_sub(peak));
        streak = if copy.net_pnl_usd < Decimal::ZERO {
            streak + 1
        } else {
            0
        };
        longest = longest.max(streak);
    }
    if worst <= -DRAWDOWN_POSITIONS.saturating_mul(max_position_usd) {
        return Some(DropReason::Drawdown);
    }
    if longest >= MAX_LOSING_STREAK {
        return Some(DropReason::LosingStreak);
    }
    let rugged: BTreeSet<&str> = record
        .copies
        .iter()
        .filter(|c| c.rug_exit)
        .map(|c| c.mint.as_str())
        .collect();
    if rugged.len() >= MAX_RUGGED_MINTS {
        return Some(DropReason::RugExposure);
    }
    let front_runs = record
        .copies
        .iter()
        .filter(|c| {
            c.leader_sold_at
                .is_some_and(|sold| sold <= c.filled_at + FRONT_RUN_WINDOW)
        })
        .count();
    if front_runs >= MAX_FRONT_RUNS {
        return Some(DropReason::FrontRunsCopiers);
    }
    let week: Vec<i64> = record
        .leader_trips
        .iter()
        .filter(|t| t.closed_at > now - TOO_FAST_WINDOW)
        .map(|t| t.hold.whole_seconds())
        .collect();
    if median(week).is_some_and(|hold| hold < rules.min_leader_hold.whole_seconds()) {
        return Some(DropReason::TooFast);
    }
    (activity(record.last_swap_at, now) == Activity::Inactive).then_some(DropReason::Inactive)
}

/// One wallet in the cluster check.
#[derive(Debug, Clone, Copy)]
pub struct Ranked<'a> {
    pub wallet: &'a str,
    pub score: Decimal,
    pub swaps: &'a [Swap],
}

/// Wallets to drop as [`DropReason::Clustered`]: two wallets that bought the
/// same mint in the same slot at least [`MIN_CLUSTER_HITS`] times are one
/// actor, and only the better scored is kept (ties: the lower address).
/// Wallets are kept best first, so a wallet is dropped only for a cluster
/// with a wallet that stays.
pub fn clustered(wallets: &[Ranked]) -> BTreeSet<String> {
    let mut ranked: Vec<&Ranked> = wallets.iter().collect();
    ranked.sort_by(|a, b| b.score.cmp(&a.score).then(a.wallet.cmp(b.wallet)));
    let buys = |w: &Ranked<'_>| -> BTreeSet<(String, u64)> {
        w.swaps
            .iter()
            .filter(|s| s.side == Side::Buy)
            .map(|s| (s.mint.clone(), s.slot))
            .collect()
    };
    let mut kept: Vec<BTreeSet<(String, u64)>> = Vec::new();
    let mut dropped = BTreeSet::new();
    for w in ranked {
        let mine = buys(w);
        if kept
            .iter()
            .any(|other| mine.intersection(other).count() >= MIN_CLUSTER_HITS)
        {
            dropped.insert(w.wallet.to_owned());
        } else {
            kept.push(mine);
        }
    }
    dropped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{d, t0};

    const SOL: u128 = 1_000_000_000;
    const FEE: u64 = 5_000;

    fn now() -> OffsetDateTime {
        t0()
    }

    fn slot(at: OffsetDateTime) -> u64 {
        ((at - OffsetDateTime::UNIX_EPOCH).whole_seconds() * 2) as u64
    }

    fn swap(mint: &str, side: Side, at: OffsetDateTime, lamports: u128) -> Swap {
        Swap {
            mint: mint.to_owned(),
            side,
            slot: slot(at),
            at,
            token_amount: 1_000_000,
            lamports,
            fee_lamports: FEE,
        }
    }

    /// One round trip: buy 1 SOL at `open`, sell all `hold` later.
    fn trip(mint: &str, open: OffsetDateTime, hold: Duration, out: u128) -> [Swap; 2] {
        [
            swap(mint, Side::Buy, open, SOL),
            swap(mint, Side::Sell, open + hold, out),
        ]
    }

    /// A wallet that passes every gate: 30 daily trips over 12 mints,
    /// held 10 minutes, two wins of 20% for every loss of 10%.
    fn good() -> Vec<Swap> {
        (0..30)
            .flat_map(|i| {
                let open = now() - WINDOW + Duration::days(i) + Duration::hours(1);
                let out = if i % 3 == 0 {
                    SOL * 9 / 10
                } else {
                    SOL * 12 / 10
                };
                trip(&format!("M{}", i % 12), open, Duration::minutes(10), out)
            })
            .collect()
    }

    fn launches() -> BTreeMap<String, Launch> {
        (0..12)
            .map(|i| {
                let at = now() - Duration::days(100);
                (format!("M{i}"), Launch { at, slot: slot(at) })
            })
            .collect()
    }

    fn eval_with(
        swaps: &[Swap],
        launches: &BTreeMap<String, Launch>,
        created: &BTreeSet<String>,
        transfers_in: &[(String, OffsetDateTime)],
        rules: GateRules,
    ) -> Evaluation {
        let history = History {
            swaps,
            launches,
            created,
            transfers_in,
        };
        evaluate(&history, rules, now())
    }

    fn verdict(swaps: &[Swap]) -> Result<Decimal, Reject> {
        eval_with(
            swaps,
            &launches(),
            &BTreeSet::new(),
            &[],
            GateRules::default(),
        )
        .verdict
    }

    #[test]
    fn a_good_wallet_passes_and_scores_its_out_of_sample_median() {
        let e = eval_with(
            &good(),
            &launches(),
            &BTreeSet::new(),
            &[],
            GateRules::default(),
        );
        assert_eq!(e.stats.round_trips, 30);
        assert_eq!(e.stats.mints, 12);
        assert_eq!(e.stats.active_days, 30);
        assert_eq!(e.stats.median_hold_secs, Some(600));
        // 20 wins of 0.2 SOL, 10 losses of 0.1, 0.00001 fees each.
        assert_eq!(
            e.stats.net_pnl_lamports,
            20 * 200_000_000 - 10 * 100_000_000 - 30 * 10_000_i128
        );
        assert_eq!(
            e.stats.profit_factor,
            Some(d("3999800000") / d("1000100000"))
        );
        // Out of sample: trips 20..29, three losses (-1000) and seven wins
        // (1999 bps): 1999 x sqrt(10).
        assert_eq!(e.verdict, Ok(d("1999") * d("3.162277")));
    }

    #[test]
    fn too_few_trips_mints_or_days_is_not_a_sample() {
        assert_eq!(verdict(&good()[..38]), Err(Reject::SampleTooSmall));
        // Trips outside the window do not count.
        let old: Vec<Swap> = good()
            .into_iter()
            .map(|mut s| {
                s.at -= Duration::days(15);
                s
            })
            .collect();
        assert_eq!(verdict(&old), Err(Reject::SampleTooSmall));
    }

    fn with_holds(short: usize, hold: Duration) -> Vec<Swap> {
        let mut swaps = good();
        for pair in swaps.chunks_mut(2).take(short) {
            pair[1].at = pair[0].at + hold;
            pair[1].slot = slot(pair[1].at);
        }
        swaps
    }

    #[test]
    fn scalpers_too_fast_to_copy_fail_the_hold_gate() {
        assert_eq!(
            verdict(&with_holds(30, Duration::seconds(20))),
            Err(Reject::HoldTooShort)
        );
    }

    #[test]
    fn the_hold_floor_is_exactly_30_seconds() {
        let s = Duration::seconds;
        // Held exactly 30 s is not shorter than 30 s.
        assert!(verdict(&with_holds(30, s(30))).is_ok());
        assert_eq!(verdict(&with_holds(30, s(29))), Err(Reject::HoldTooShort));
        // 3 of 30 short is 10%: allowed. 4 is not.
        assert!(verdict(&with_holds(3, s(29))).is_ok());
        assert_eq!(verdict(&with_holds(4, s(29))), Err(Reject::HoldTooShort));
        // The profile may raise the floor, never lower it.
        let raised = GateRules {
            min_leader_hold: s(60),
            ..GateRules::default()
        };
        let lowered = GateRules {
            min_leader_hold: s(1),
            ..GateRules::default()
        };
        let run = |swaps: &[Swap], rules| {
            eval_with(swaps, &launches(), &BTreeSet::new(), &[], rules).verdict
        };
        assert_eq!(
            run(&with_holds(30, s(30)), raised),
            Err(Reject::HoldTooShort)
        );
        assert_eq!(
            run(&with_holds(30, s(29)), lowered),
            Err(Reject::HoldTooShort)
        );
    }

    #[test]
    fn dust_or_an_early_small_buy_does_not_stretch_the_hold() {
        let s = Duration::seconds;
        // Sell 98% after 2 s and keep 2% for 10 minutes.
        let dust: Vec<Swap> = good()
            .chunks(2)
            .flat_map(|pair| {
                let (buy, sell) = (&pair[0], &pair[1]);
                let mut quick = swap(&sell.mint, Side::Sell, buy.at + s(2), sell.lamports);
                quick.token_amount = 980_000;
                let mut rest = swap(&sell.mint, Side::Sell, buy.at + s(600), 0);
                rest.token_amount = 20_000;
                [buy.clone(), quick, rest]
            })
            .collect();
        let trips = round_trips(&dust);
        assert_eq!(trips.len(), 30);
        assert!(trips.iter().all(|t| t.hold == s(2)));
        assert_eq!(trips[0].closed_at - trips[0].opened_at, s(600));
        assert_eq!(verdict(&dust), Err(Reject::HoldTooShort));
        // A 1% buy 10 minutes early, then the real buy, sold 2 s later.
        let early: Vec<Swap> = good()
            .chunks(2)
            .flat_map(|pair| {
                let (buy, sell) = (&pair[0], &pair[1]);
                let mut small = swap(&buy.mint, Side::Buy, buy.at - s(600), SOL / 100);
                small.token_amount = 10_000;
                let mut sell = sell.clone();
                sell.token_amount = 1_010_000;
                sell.at = buy.at + s(2);
                sell.slot = slot(sell.at);
                [small, buy.clone(), sell]
            })
            .collect();
        let trips = round_trips(&early);
        assert!(trips.iter().all(|t| t.hold == s(2)));
        assert_eq!(verdict(&early), Err(Reject::HoldTooShort));
    }

    #[test]
    fn quick_cycles_or_a_fast_partial_dump_set_the_hold() {
        let s = Duration::seconds;
        let at = now();
        let part = |side, secs: i64, tokens| Swap {
            token_amount: tokens,
            ..swap("A", side, at + s(secs), SOL)
        };
        // Sell 60% at 60 s, then ten 2 s buy-and-sell cycles around the bag.
        let mut cycles = vec![part(Side::Buy, 0, 1_000_000), part(Side::Sell, 60, 600_000)];
        for k in 0..10 {
            cycles.push(part(Side::Buy, 100 + 10 * k, 100_000));
            cycles.push(part(Side::Sell, 102 + 10 * k, 100_000));
        }
        cycles.push(part(Side::Sell, 1_000, 400_000));
        let trips = round_trips(&cycles);
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].hold, s(2));
        assert_eq!(trips[0].closed_at - trips[0].opened_at, s(1_000));
        // 49% sold at 2 s, the rest at 600 s: a tight copier left at 2 s.
        let dump = [
            part(Side::Buy, 0, 1_000_000),
            part(Side::Sell, 2, 490_000),
            part(Side::Sell, 600, 510_000),
        ];
        assert_eq!(round_trips(&dump)[0].hold, s(2));
        // A sale under the tightest exit share does not end the cycle.
        let trim = [
            part(Side::Buy, 0, 1_000_000),
            part(Side::Sell, 2, 99_999),
            part(Side::Sell, 600, 900_001),
        ];
        assert_eq!(round_trips(&trim)[0].hold, s(600));
    }

    #[test]
    fn snipers_buying_at_launch_are_rejected() {
        // M0 and M1 hold 6 of 30 buys; launched 10 s before each buy.
        let swaps = good();
        let mut sniped = launches();
        for s in swaps.iter().filter(|s| s.side == Side::Buy) {
            if s.mint == "M0" || s.mint == "M1" {
                let at = s.at - Duration::seconds(10);
                sniped.insert(s.mint.clone(), Launch { at, slot: slot(at) });
            }
        }
        let run = |l: &BTreeMap<String, Launch>| {
            eval_with(&swaps, l, &BTreeSet::new(), &[], GateRules::default()).verdict
        };
        assert_eq!(run(&sniped), Err(Reject::LaunchSniper));
        // Buying in the creation slot counts however old the clock says.
        let mut same_slot = launches();
        for mint in ["M0", "M1"] {
            let last_buy = swaps
                .iter()
                .filter(|s| s.mint == mint)
                .map(|s| s.slot)
                .max();
            same_slot.get_mut(mint).unwrap().slot = last_buy.unwrap();
        }
        assert_eq!(run(&same_slot), Err(Reject::LaunchSniper));
        // An unknown launch fails closed.
        let mut unknown = launches();
        unknown.remove("M0");
        unknown.remove("M1");
        assert_eq!(run(&unknown), Err(Reject::LaunchSniper));
        // One mint (3 of 30 buys, 10%) is allowed.
        unknown.insert("M0".into(), launches()["M0"]);
        assert!(run(&unknown).is_ok());
    }

    #[test]
    fn same_slot_buy_and_sell_or_too_many_swaps_is_a_bot() {
        // One trip bought and sold in the same slot: 2 of 60 swaps.
        let mut swaps = good();
        swaps[3].slot = swaps[2].slot;
        assert_eq!(verdict(&swaps), Err(Reject::Bot));
        // 201 swaps in one day.
        let mut busy = good();
        let at = now() - Duration::days(2);
        busy.extend((0..201).map(|i| {
            let mut s = swap("ELSE", Side::Sell, at + Duration::seconds(i), 1);
            s.slot = slot(s.at);
            s
        }));
        assert_eq!(verdict(&busy), Err(Reject::Bot));
    }

    #[test]
    fn insiders_trading_their_own_or_gifted_mints_are_rejected() {
        let swaps = good();
        let run = |created: &BTreeSet<String>, transfers: &[(String, OffsetDateTime)]| {
            eval_with(
                &swaps,
                &launches(),
                created,
                transfers,
                GateRules::default(),
            )
            .verdict
        };
        // M0 is 6 of 60 swaps: 10%.
        assert_eq!(
            run(&BTreeSet::from(["M0".to_owned()]), &[]),
            Err(Reject::Insider)
        );
        let early = now() - Duration::days(40);
        assert_eq!(
            run(&BTreeSet::new(), &[("M0".into(), early)]),
            Err(Reject::Insider)
        );
        // Tokens received after the first buy are not an insider's.
        assert!(run(&BTreeSet::new(), &[("M0".into(), now())]).is_ok());
    }

    #[test]
    fn wash_trading_is_rejected() {
        // 7 of 30 trips (23%) round-trip at cost, inside their fees.
        let mut swaps = good();
        for pair in swaps.chunks_mut(2).filter(|p| p[1].lamports > SOL).take(7) {
            pair[1].lamports = SOL + 1_000;
        }
        assert_eq!(verdict(&swaps), Err(Reject::WashTrading));
        // Huge volume for a thin net: +3% / -3%, 60 SOL for 0.3 SOL.
        let mut thin = good();
        for pair in thin.chunks_mut(2) {
            pair[1].lamports = if pair[1].lamports > SOL {
                SOL * 103 / 100
            } else {
                SOL * 97 / 100
            };
        }
        assert_eq!(verdict(&thin), Err(Reject::WashTrading));
    }

    #[test]
    fn one_lottery_win_is_not_a_record() {
        // Trip 1 sells for 100 SOL: more than half of all profit.
        let mut swaps = good();
        swaps[3].lamports = 100 * SOL;
        assert_eq!(verdict(&swaps), Err(Reject::NotProfitable));
    }

    #[test]
    fn out_of_sample_needs_five_trips_and_a_positive_median() {
        // Only trips 20..23 fall in the last 10 days.
        assert_eq!(verdict(&good()[..48]), Err(Reject::NotProfitable));
        assert!(verdict(&good()[..50]).is_ok());
        // Out of sample is net positive (4 x +30%, 6 x -5%) but its median
        // trip loses.
        let mut swaps = good();
        for (i, pair) in swaps.chunks_mut(2).enumerate().skip(20) {
            pair[1].lamports = if i < 26 {
                SOL * 95 / 100
            } else {
                SOL * 13 / 10
            };
        }
        assert_eq!(verdict(&swaps), Err(Reject::NotProfitable));
    }

    #[test]
    fn profit_must_hold_in_and_out_of_sample() {
        // The last 10 days all lose.
        let mut swaps = good();
        for pair in swaps.chunks_mut(2).skip(20) {
            pair[1].lamports = SOL / 2;
        }
        assert_eq!(verdict(&swaps), Err(Reject::NotProfitable));
    }

    #[test]
    fn round_trips_close_on_dust_and_ignore_unheld_sells() {
        let at = now();
        let mut swaps = vec![
            swap("A", Side::Sell, at, SOL),
            swap("A", Side::Buy, at + Duration::seconds(1), SOL),
            swap("A", Side::Buy, at + Duration::seconds(2), SOL),
        ];
        // Sells 99% of the 2 000 000 bought: the rest is dust.
        let mut sell = swap("A", Side::Sell, at + Duration::seconds(60), 3 * SOL);
        sell.token_amount = 1_980_000;
        swaps.push(sell);
        let trips = round_trips(&swaps);
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].opened_at, at + Duration::seconds(1));
        // From the last buy to the sale: 58 s.
        assert_eq!(trips[0].hold, Duration::seconds(58));
        assert_eq!(
            (trips[0].cost_lamports, trips[0].proceeds_lamports),
            (2 * SOL, 3 * SOL)
        );
        assert_eq!(trips[0].fees_lamports, 3 * u128::from(FEE));
        assert_eq!(trips[0].return_bps(), Some(4_999));
        // Selling more than held credits only the held part.
        let mut over = swap("B", Side::Sell, at + Duration::seconds(5), 2 * SOL);
        over.token_amount = 2_000_000;
        let trips = round_trips(&[swap("B", Side::Buy, at, SOL), over]);
        assert_eq!(trips[0].proceeds_lamports, SOL);
        // A total loss with fees stays within the schema bounds, and a
        // sale dated before its buy holds for zero, not less.
        let mut lost = swap("D", Side::Sell, at - Duration::seconds(5), 0);
        lost.slot = slot(at) + 1;
        lost.fee_lamports = 100_000_000;
        let trips = round_trips(&[swap("D", Side::Buy, at, SOL), lost]);
        assert_eq!(trips[0].return_bps(), Some(MIN_STORED_BPS));
        assert_eq!(trips[0].hold, Duration::ZERO);
        // Hostile amounts are skipped.
        let mut huge = swap("C", Side::Buy, at, u128::MAX);
        assert!(round_trips(&[huge.clone()]).is_empty());
        huge.lamports = 1;
        huge.token_amount = u128::MAX;
        assert!(round_trips(&[huge.clone()]).is_empty());
        huge.token_amount = 1;
        huge.fee_lamports = u64::MAX;
        assert!(round_trips(&[huge]).is_empty());
    }

    fn signals(returns: i64, lateness: i64, n: usize) -> Vec<ShadowSignal> {
        vec![
            ShadowSignal {
                copy_return_bps: returns,
                lateness_bps: lateness,
            };
            n
        ]
    }

    #[test]
    fn probation_needs_ten_signals_a_positive_median_and_low_lateness() {
        assert_eq!(probation(&signals(500, 100, 9)), Probation::Pending);
        assert_eq!(probation(&signals(500, 800, 10)), Probation::Follow);
        assert_eq!(probation(&signals(500, 801, 10)), Probation::Fail);
        assert_eq!(probation(&signals(0, 100, 10)), Probation::Fail);
        // The median, not the mean: one big win does not carry it.
        let mut lucky = signals(-100, 100, 9);
        lucky.extend(signals(100_000, 100, 1));
        assert_eq!(probation(&lucky), Probation::Fail);
    }

    fn copy(pnl: &str, minutes: i64) -> CopyTrade {
        CopyTrade {
            mint: format!("C{minutes}"),
            filled_at: now() - Duration::days(1) + Duration::minutes(minutes),
            net_pnl_usd: d(pnl),
            rug_exit: false,
            leader_sold_at: None,
        }
    }

    fn drop_for(
        copies: &[CopyTrade],
        trips: &[RoundTrip],
        last: Option<OffsetDateTime>,
    ) -> Option<DropReason> {
        let record = FollowRecord {
            copies,
            leader_trips: trips,
            last_swap_at: last,
        };
        drop_reason(&record, d("25"), GateRules::default(), now())
    }

    #[test]
    fn each_drop_rule() {
        let recent = Some(now() - Duration::days(1));
        let drop = |copies: &[CopyTrade]| drop_for(copies, &[], recent);
        assert_eq!(drop(&[copy("10", 0), copy("-5", 1)]), None);
        // Drawdown from the peak of 2 x 25.
        assert_eq!(
            drop(&[copy("10", 0), copy("-30", 1), copy("1", 2), copy("-21", 3)]),
            Some(DropReason::Drawdown)
        );
        assert_eq!(
            drop(&[copy("10", 0), copy("-30", 1), copy("1", 2), copy("-20", 3)]),
            None
        );
        // Five losses in a row; four, a win and four do not.
        let losses: Vec<CopyTrade> = (0..5).map(|i| copy("-1", i)).collect();
        assert_eq!(drop(&losses), Some(DropReason::LosingStreak));
        let mut broken = losses[..4].to_vec();
        broken.push(copy("1", 9));
        broken.extend(losses[..4].iter().cloned());
        assert_eq!(drop(&broken), None);
        // Rug exits in two mints; two in one mint are one exposure.
        let mut rugs = vec![copy("1", 0), copy("1", 1)];
        rugs.iter_mut().for_each(|c| c.rug_exit = true);
        assert_eq!(drop(&rugs), Some(DropReason::RugExposure));
        rugs[1].mint = rugs[0].mint.clone();
        assert_eq!(drop(&rugs), None);
        // The leader sold within a minute of three of our fills.
        let mut fronted: Vec<CopyTrade> = (0..3).map(|i| copy("1", i)).collect();
        for c in &mut fronted {
            c.leader_sold_at = Some(c.filled_at + FRONT_RUN_WINDOW);
        }
        assert_eq!(drop(&fronted), Some(DropReason::FrontRunsCopiers));
        fronted[0].leader_sold_at = Some(fronted[0].filled_at + Duration::seconds(61));
        assert_eq!(drop(&fronted), None);
        // The leader's last week has a median hold under 30 s; older trips
        // do not count.
        let fast: Vec<RoundTrip> = round_trips(&with_holds(30, Duration::seconds(20)));
        let ago = |days| {
            fast.iter()
                .cloned()
                .map(|mut t| {
                    t.closed_at = now() - Duration::days(days);
                    t.opened_at = t.closed_at - Duration::seconds(20);
                    t
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(drop_for(&[], &ago(1), recent), Some(DropReason::TooFast));
        assert_eq!(drop_for(&[], &ago(8), recent), None);
        // Dormant after 14 days, inactive after 30.
        let quiet = |days| Some(now() - Duration::days(days));
        assert_eq!(activity(quiet(13), now()), Activity::Active);
        assert_eq!(activity(quiet(14), now()), Activity::Dormant);
        assert_eq!(drop_for(&[], &[], quiet(29)), None);
        assert_eq!(drop_for(&[], &[], quiet(30)), Some(DropReason::Inactive));
        assert_eq!(drop_for(&[], &[], None), Some(DropReason::Inactive));
    }

    #[test]
    fn clustered_wallets_keep_only_the_better_one() {
        let buys = |slots: &[u64]| -> Vec<Swap> {
            slots
                .iter()
                .map(|&s| Swap {
                    slot: s,
                    ..swap("X", Side::Buy, now(), SOL)
                })
                .collect()
        };
        let (a, b, c) = (buys(&[1, 2, 3, 4]), buys(&[1, 2, 3]), buys(&[3, 4, 9]));
        let ranked = [
            Ranked {
                wallet: "b",
                score: d("5"),
                swaps: &b,
            },
            Ranked {
                wallet: "a",
                score: d("10"),
                swaps: &a,
            },
            Ranked {
                wallet: "c",
                score: d("1"),
                swaps: &c,
            },
        ];
        // b shares slots 1-3 with a: one actor, a scores better. c shares two.
        assert_eq!(clustered(&ranked), BTreeSet::from(["b".to_owned()]));
        // A sale in the same slot is not a shared buy.
        let mut sells = b.clone();
        sells.iter_mut().for_each(|s| s.side = Side::Sell);
        let ranked = [
            Ranked {
                wallet: "a",
                score: d("10"),
                swaps: &a,
            },
            Ranked {
                wallet: "b",
                score: d("5"),
                swaps: &sells,
            },
        ];
        assert!(clustered(&ranked).is_empty());
    }

    #[test]
    fn names_match_schema_0026() {
        let reasons = [
            DropReason::Drawdown,
            DropReason::LosingStreak,
            DropReason::RugExposure,
            DropReason::FrontRunsCopiers,
            DropReason::TooFast,
            DropReason::Inactive,
            DropReason::Clustered,
            DropReason::ClaudeReview,
        ]
        .map(DropReason::as_str);
        assert_eq!(
            reasons,
            [
                "drawdown",
                "losing_streak",
                "rug_exposure",
                "front_runs_copiers",
                "too_fast",
                "inactive",
                "clustered",
                "claude_review"
            ]
        );
        let statuses = [
            WalletStatus::Candidate,
            WalletStatus::Probation,
            WalletStatus::Followed,
            WalletStatus::Dropped,
        ]
        .map(WalletStatus::as_str);
        assert_eq!(statuses, ["candidate", "probation", "followed", "dropped"]);
        let sources = [WalletSource::Owner, WalletSource::Discovered].map(WalletSource::as_str);
        assert_eq!(sources, ["owner", "discovered"]);
    }
}
