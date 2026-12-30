//! Copy trading in the PAPER trader: paper copies of followed wallets.
//!
//! The [`follower`] polls the followed and probation wallets (reads only)
//! and sends their swaps through a bounded queue to the paper task, which
//! stays the ledger's only writer. A followed wallet's buy is filled at a
//! fresh Jupiter quote taken `decision_delay_ms` after the swap was seen,
//! past the hard filter, the rug checks and the same limits as every other
//! entry; the position exits when the leader sells most of what it held
//! right after its last buy (`leader_exit`), and by its code stops like
//! every position. A probation wallet's swaps are quoted the same way but
//! open nothing (`shadow`). Once a day [`score`] rescores the wallets and
//! moves them along candidate, probation, followed and dropped. Code decides
//! every signal; nothing here is an order.

pub mod follower;
pub mod score;
pub mod store;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration as StdDuration;

use jarvis_market_data::dexscreener::Pair;
use jarvis_market_data::swaps::{self as swaps, Quote, SwapEvent};
use jarvis_onchain::config::{CopyParams, Family, FilterOverrides, StrategyConfig};
use jarvis_onchain::copy::{self as onchain_copy, GateRules, Side};
use jarvis_onchain::filter::{self, FilterRules, Verdict};
use jarvis_onchain::paper::{self, Fill, Mark};
use jarvis_store::Database;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use time::OffsetDateTime;
use tokio::time::Instant;

use self::store::{Outcome, Signal, SkipReason};
use super::store::{self as paper_store, CostKind, Strategy};
use super::store::{Trip, TripClose};
use super::{
    bounded, exit_slippage_bps, fetch_pairs, ledger_clock, limits, load_book, main_pair, marks_of,
    risk_capped, rug, seed_disabled, Book, Limits, MarketSource, PaperHandle, PaperProfile,
    PaperTask, Rules, TickStats, TxSwap, Version,
};

/// The copy strategy. Claude cannot create another one.
pub const COPY_STRATEGY_ID: &str = "copy-leaders";
/// Swaps waiting for the paper task, in the queue and once received.
pub const SIGNAL_QUEUE: usize = 64;
/// One received swap is handled within this, its observation, rug checks
/// and quote included ...
const SWAP_TIMEOUT: StdDuration = StdDuration::from_secs(20);
/// ... and no further swap is started this long into a run; the rest wait
/// for the next run, after the tick if one is due.
const RUN_BUDGET: StdDuration = StdDuration::from_secs(25);
/// The ledger reads a run starts with.
const LEDGER_TIMEOUT: StdDuration = StdDuration::from_secs(20);
/// After a failed run the next waits this long, doubling up to the max.
const RETRY_AFTER: StdDuration = StdDuration::from_secs(5);
const RETRY_MAX: StdDuration = StdDuration::from_secs(5 * 60);
/// Runs a sale may fail before it is dropped.
const MAX_SALE_ATTEMPTS: u32 = 5;
/// A whole copy run, or the copy work after a tick, as a backstop:
/// [`LEDGER_TIMEOUT`] plus [`RUN_BUDGET`] and one [`SWAP_TIMEOUT`]. When it
/// fires, the swap in hand is lost; the others are still queued, and the
/// next run reloads the ledger. Copy runs and ticks take turns in the one
/// paper task, so the ledger keeps a single writer.
pub const COPY_TIMEOUT: StdDuration = StdDuration::from_secs(75);
/// One fresh observation of a copied mint ...
const OBSERVE_TIMEOUT: StdDuration = StdDuration::from_secs(5);
/// ... its rug checks ...
const RUG_TIMEOUT: StdDuration = StdDuration::from_secs(5);
/// ... and one quote, or one leader balance.
const QUOTE_TIMEOUT: StdDuration = StdDuration::from_secs(5);
/// Open shadow copies kept; the oldest is forgotten beyond this.
const MAX_SHADOWS: usize = 64;
/// The highest roll: an attempt that lands unless every attempt fails.
/// Shadows assume their attempts land.
const LANDS: Decimal = Decimal::from_parts(999_999, 0, 0, false, 6);
/// USDC has 6 decimals, SOL 9.
const USDC_DECIMALS: u8 = 6;
const SOL_DECIMALS: u8 = 9;

/// The copy seed: one strategy for every followed wallet, under the hard
/// filters (pool at least an hour old, $50k liquidity). Sizing ignores the
/// leader's size.
pub fn copy_seed() -> StrategyConfig {
    let hour = 3_600;
    StrategyConfig {
        id: COPY_STRATEGY_ID.to_owned(),
        version: 1,
        parent: None,
        family: Family::Copy,
        entry: Vec::new(),
        position_share_bps: 10_000,
        max_liquidity_share_bps: 100,
        take_profit_bps: 10_000,
        stop_loss_bps: 2_000,
        trailing_stop_bps: Some(2_500),
        liquidity_drop_exit_bps: 3_000,
        max_hold_secs: 6 * hour,
        entry_slippage_bps: 150,
        exit_slippage_bps: 800,
        max_entries_per_day: 5,
        token_cooldown_secs: 6 * hour,
        filters: FilterOverrides {
            min_liquidity_usd: Some(Decimal::from(50_000)),
            min_pool_age_secs: Some(hour),
            ..FilterOverrides::default()
        },
        copy: Some(CopyParams::default()),
    }
}

/// Record the copy seed, disabled: only the owner's signed enable starts
/// it. Called only for a profile with a `copy` section, so a Core without
/// one never writes the `copy` family. Idempotent, at the next free
/// version above the A, B and C seeds'.
pub async fn seed(db: &Database, base: &FilterRules) -> Result<(), &'static str> {
    seed_disabled(db, base, copy_seed()).await
}

/// The profile's copy gate thresholds, raised by the copy strategy's
/// active version (Claude's review may raise them, never lower them).
/// Without a copy strategy, the profile's own; `Err` when the version
/// cannot be read, so nothing is scored on looser gates.
pub(crate) async fn gates(db: &Database, profile: GateRules) -> Result<GateRules, &'static str> {
    let strategies = bounded("strategies", paper_store::list_strategies(db)).await?;
    let Some(strategy) = strategies.iter().find(|s| s.id == COPY_STRATEGY_ID) else {
        return Ok(profile);
    };
    let stored = paper_store::version_params(db, strategy.active_version);
    let params = match bounded("strategy version", stored).await? {
        Some((Some(owner), params)) if owner == strategy.id => {
            serde_json::from_str::<StrategyConfig>(&params)
                .ok()
                .and_then(|config| config.copy)
        }
        _ => None,
    };
    params
        .map(|p| p.gates(profile))
        .ok_or("copy version unreadable")
}

/// One swap of a polled wallet, as the follower saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaderSwap {
    pub wallet: String,
    /// The wallet was on probation when polled: quoted, never traded.
    pub probation: bool,
    /// The wallet was polled only for the exits of held positions (dropped,
    /// disabled by the owner or beyond the polled wallets): never entered.
    pub exits_only: bool,
    pub signature: String,
    pub mint: String,
    pub side: Side,
    pub slot: u64,
    pub leader_at: OffsetDateTime,
    pub detected_at: OffsetDateTime,
    pub decimals: u8,
    /// Raw units of the mint the wallet held right after the swap.
    pub held_after: u128,
    /// The swap's size in lamports; a USD quote converted at the SOL price.
    pub lamports: u128,
    /// The leader's price per whole token, in USD.
    pub price_usd: Decimal,
}

/// `amount` raw units with `decimals` as whole units; `None` if it does not
/// fit.
fn whole(amount: u128, decimals: u8) -> Option<Decimal> {
    Decimal::try_from_i128_with_scale(i128::try_from(amount).ok()?, u32::from(decimals)).ok()
}

/// Whole `tokens` as raw units, rounded down.
fn raw_amount(tokens: Decimal, decimals: u8) -> Option<u64> {
    let scale = Decimal::from(10u64.checked_pow(u32::from(decimals))?);
    tokens.checked_mul(scale)?.floor().to_u64()
}

impl LeaderSwap {
    /// `event` of `wallet`, priced with SOL at `sol_usd`. Without a SOL
    /// price a SOL-quoted swap has price 0 and a USD-quoted one 0 lamports:
    /// enough to follow a leader's exit, never to enter. `None` without a
    /// block time, or for amounts that cannot be priced.
    pub fn new(
        wallet: &str,
        probation: bool,
        event: &SwapEvent,
        sol_usd: Option<Decimal>,
        detected_at: OffsetDateTime,
    ) -> Option<Self> {
        let leader_at = OffsetDateTime::from_unix_timestamp(event.block_time?).ok()?;
        let tokens = whole(event.token_amount, event.token_decimals)?;
        let sol_usd = sol_usd.filter(|price| *price > Decimal::ZERO);
        if tokens <= Decimal::ZERO {
            return None;
        }
        let (usd, lamports) = match (event.quote, sol_usd) {
            (Quote::Sol, Some(sol_usd)) => (
                whole(event.quote_amount, SOL_DECIMALS)?.checked_mul(sol_usd)?,
                event.quote_amount,
            ),
            (Quote::Sol, None) => (Decimal::ZERO, event.quote_amount),
            (Quote::Usdc | Quote::Usdt, sol_usd) => {
                let usd = whole(event.quote_amount, USDC_DECIMALS)?;
                let lamports = match sol_usd {
                    Some(sol_usd) => usd
                        .checked_div(sol_usd)?
                        .checked_mul(Decimal::from(1_000_000_000u64))?
                        .floor()
                        .to_u128()?,
                    None => 0,
                };
                (usd, lamports)
            }
        };
        Some(Self {
            wallet: wallet.to_owned(),
            probation,
            exits_only: false,
            signature: event.signature.clone(),
            mint: event.mint.clone(),
            side: side(event.side),
            slot: event.slot,
            leader_at,
            detected_at,
            decimals: event.token_decimals,
            held_after: event.token_after,
            lamports,
            price_usd: usd.checked_div(tokens)?,
        })
    }
}

fn side(side: swaps::Side) -> Side {
    match side {
        swaps::Side::Buy => Side::Buy,
        swaps::Side::Sell => Side::Sell,
    }
}

/// `event` as the copy gates read it: SOL-quoted swaps only, other quotes
/// are left out.
pub fn scored_swap(event: &SwapEvent) -> Option<onchain_copy::Swap> {
    if event.quote != Quote::Sol {
        return None;
    }
    Some(onchain_copy::Swap {
        mint: event.mint.clone(),
        side: side(event.side),
        slot: event.slot,
        at: OffsetDateTime::from_unix_timestamp(event.block_time?).ok()?,
        token_amount: event.token_amount,
        lamports: event.quote_amount,
        fee_lamports: event.fee_lamports,
    })
}

/// The leader sold at least `share_bps` of `base`, what it held right after
/// its last buy (the base of [`onchain_copy::RoundTrip::hold`]), and holds
/// `held_after` now.
fn leader_out(held_after: u128, base: u128, share_bps: u32) -> bool {
    let keep = 10_000u128.saturating_sub(u128::from(share_bps));
    held_after.saturating_mul(10_000) <= base.saturating_mul(keep)
}

/// What the API shows of the running follower.
pub struct CopyConfig {
    pub gates: GateRules,
    pub max_position_usd: Decimal,
    pub budget: follower::SharedBudget,
}

/// Shared between the paper task, the follower and the API.
#[derive(Default)]
pub struct CopyHandle {
    /// Wallets the owner disabled since the follower last read them, so
    /// their entries stop at once. The stored flag is authoritative.
    disabled: Mutex<HashSet<String>>,
    /// Leaders of the held copy positions: polled even while paused or
    /// disabled, so their exits follow.
    held: Mutex<HashSet<String>>,
    /// Set when the follower starts, that is when the profile has a `copy`
    /// section.
    config: OnceLock<CopyConfig>,
    /// Open challenges to enable a wallet again. `strategy_id` holds the
    /// wallet's address; `version` and `config_sha256` are unused (zero).
    pub enable_challenges: Mutex<super::EnableChallenges>,
    /// Held across an owner disable's or enable's database and memory
    /// updates, so the two never interleave.
    pub owner_writes: tokio::sync::Mutex<()>,
    /// Wallets the owner enabled again (back on probation) that the
    /// follower has not read since: their swaps are shadowed whatever
    /// status the follower last read.
    reprobation: Mutex<HashSet<String>>,
}

impl CopyHandle {
    /// Record the follower's settings and return the daily RPC budget it
    /// shares with the API. A later call keeps the first settings.
    pub fn configure(
        &self,
        gates: GateRules,
        max_position_usd: Decimal,
        now: OffsetDateTime,
    ) -> follower::SharedBudget {
        let config = self.config.get_or_init(|| CopyConfig {
            gates,
            max_position_usd,
            budget: Arc::new(Mutex::new(follower::Budget::restarted(
                follower::DAILY_RPC_BUDGET,
                now,
            ))),
        });
        config.budget.clone()
    }

    /// `None` while copy is off.
    pub fn config(&self) -> Option<&CopyConfig> {
        self.config.get()
    }

    /// Stop copying `wallet` at once (the owner disabled it). Its held
    /// positions still exit.
    pub fn disable_now(&self, wallet: &str) {
        if let Ok(mut set) = self.disabled.lock() {
            set.insert(wallet.to_owned());
        }
    }

    /// The owner enabled `wallet` again.
    pub fn clear_disabled(&self, wallet: &str) {
        if let Ok(mut set) = self.disabled.lock() {
            set.remove(wallet);
        }
    }

    /// A poisoned lock counts as disabled.
    pub fn disabled(&self, wallet: &str) -> bool {
        self.disabled
            .lock()
            .map_or(true, |set| set.contains(wallet))
    }

    /// The owner enabled `wallet` again, after its database write: shadow
    /// it until the follower has read the wallets anew.
    pub fn reprobation(&self, wallet: &str) {
        if let Ok(mut set) = self.reprobation.lock() {
            set.insert(wallet.to_owned());
        }
    }

    /// A poisoned lock counts as on probation.
    pub fn on_reprobation(&self, wallet: &str) -> bool {
        self.reprobation
            .lock()
            .map_or(true, |set| set.contains(wallet))
    }

    /// Taken before the follower reads the wallets ...
    pub(super) fn reprobation_pending(&self) -> HashSet<String> {
        self.reprobation
            .lock()
            .map(|set| set.clone())
            .unwrap_or_default()
    }

    /// ... and cleared once that read succeeded: those enables were written
    /// before it, so it saw them. A later enable stays.
    pub(super) fn reprobation_read(&self, read: &HashSet<String>) {
        if let Ok(mut set) = self.reprobation.lock() {
            set.retain(|wallet| !read.contains(wallet));
        }
    }

    pub fn held_leaders(&self) -> HashSet<String> {
        self.held.lock().map(|set| set.clone()).unwrap_or_default()
    }

    /// Set by the paper task.
    pub fn set_held_leaders(&self, leaders: HashSet<String>) {
        if let Ok(mut set) = self.held.lock() {
            *set = leaders;
        }
    }
}

/// A received swap waiting for its fill time.
#[derive(Debug)]
struct Pending {
    /// Arrival order, which is the leader's order: the follower sends each
    /// wallet's swaps in slot and transaction order.
    seq: u64,
    due: Instant,
    swap: LeaderSwap,
    /// The leader's sale that sold out of this buy before our fill.
    sold_by: Option<LeaderSwap>,
    /// Runs that failed on this sale.
    attempts: u32,
}

/// A held copy position's leader.
#[derive(Debug, Clone)]
struct Leader {
    wallet: String,
    mint: String,
    /// The slot of the leader's buy we copied: an earlier sale is not its
    /// exit.
    slot: u64,
    /// Known from the copied swap; read again after a restart.
    decimals: Option<u8>,
    /// What the leader held right after its last buy of the mint.
    base: u128,
    /// The leader has sold out; the exit is retried until it fills.
    exit_due: bool,
    /// The sale that triggered the exit, recorded when the exit fills.
    exit_swap: Option<LeaderSwap>,
}

/// A probation wallet's buy as we would have copied it.
#[derive(Debug, Clone)]
struct Shadow {
    opened: Instant,
    tokens: Decimal,
    base: u128,
    decimals: u8,
    version: u32,
    exit_slippage_bps: u32,
}

/// Copy state the paper task keeps between runs. Everything else is
/// reloaded.
#[derive(Default)]
pub(super) struct CopyState {
    pending: VecDeque<Pending>,
    /// Held copy trips by trip id.
    leaders: HashMap<String, Leader>,
    /// Held copy trips whose leader is unknown (its signal is gone).
    unmapped: HashSet<String>,
    /// Open shadow copies by wallet and mint.
    shadows: HashMap<(String, String), Shadow>,
    /// The copy strategy's version and parameters as last read.
    strategy: Option<(u32, CopyParams)>,
    next_seq: u64,
    /// Runs failed in a row, and when the next may start.
    failures: u32,
    retry_at: Option<Instant>,
}

/// The copy strategy, enabled or not.
#[derive(Clone, Copy)]
struct CopyStrategy<'a> {
    id: &'a str,
    version: u32,
    config: &'a StrategyConfig,
    filter: &'a FilterRules,
    params: CopyParams,
    /// Enabled, and the profile has its `copy` section.
    enabled: bool,
}

fn copy_strategy<'a>(
    p: &PaperProfile,
    strategies: &'a Result<Vec<Strategy>, &'static str>,
    versions: &'a HashMap<u32, Version>,
) -> Option<CopyStrategy<'a>> {
    strategies.iter().flatten().find_map(|s| {
        let Some(Version {
            strategy_id: Some(owner),
            rules: Rules::Config { config, filter },
        }) = versions.get(&s.active_version)
        else {
            return None;
        };
        let params = config.copy.filter(|_| *owner == s.id)?;
        Some(CopyStrategy {
            id: s.id.as_str(),
            version: s.active_version,
            config,
            filter,
            params,
            enabled: s.enabled && p.copy.is_some(),
        })
    })
}

/// The ledger and market data one copy run works on.
struct Ledger {
    held: Vec<Trip>,
    stamp: Box<dyn FnMut() -> OffsetDateTime + Send>,
    book: Result<Book, &'static str>,
    strategies: Result<Vec<Strategy>, &'static str>,
    pairs: Vec<Pair>,
    marks: BTreeMap<String, Mark>,
    paused: bool,
    now: OffsetDateTime,
}

/// What handling one swap works on.
struct Env<'t, 'a> {
    db: &'t Database,
    source: &'t dyn MarketSource,
    p: &'t PaperProfile,
    handle: &'t PaperHandle,
    versions: &'t HashMap<u32, Version>,
    lim: &'t mut Limits<'a>,
    copy: Option<CopyStrategy<'a>>,
    held: &'t mut Vec<Trip>,
    pairs: &'t [Pair],
    roll: &'t mut (dyn FnMut() -> Decimal + Send),
    stamp: &'t mut (dyn FnMut() -> OffsetDateTime + Send),
    rug: &'t mut rug::RugState,
    state: &'t mut CopyState,
    /// Mints whose copy closed this run: their cooldown, which the book
    /// counts from the next run on.
    closed: HashSet<String>,
    /// A stored pause, or the pause state could not be read.
    paused: bool,
    book_ok: bool,
}

impl Env<'_, '_> {
    fn paused(&self) -> bool {
        self.paused || self.handle.paused()
    }

    fn share_bps(&self) -> u32 {
        self.copy
            .map_or(CopyParams::default(), |c| c.params)
            .leader_exit_share_bps
    }

    /// Record what paper did with `swap`. Best effort: a lost row must not
    /// stop trading.
    async fn record(
        &mut self,
        swap: &LeaderSwap,
        version: u32,
        fill: Option<(OffsetDateTime, Decimal)>,
        outcome: Outcome,
    ) {
        let lateness =
            fill.and_then(|(_, ours)| paper::lateness_bps(swap.side, ours, swap.price_usd));
        let signal = Signal {
            id: uuid::Uuid::now_v7().to_string(),
            wallet: swap.wallet.clone(),
            mint: swap.mint.clone(),
            side: swap.side,
            leader_signature: swap.signature.clone(),
            slot: swap.slot,
            leader_at: swap.leader_at,
            detected_at: swap.detected_at,
            fill_at: fill.map(|(at, _)| at),
            leader_price_usd: swap.price_usd,
            our_price_usd: fill.map(|(_, price)| price),
            lateness_bps: lateness,
            outcome,
            strategy_version: version,
        };
        let _ = bounded("copy signal", store::insert_signal(self.db, &signal)).await;
    }
}

impl PaperTask {
    /// Take a swap from the follower: a buy waits for its fill time, a sale
    /// is due at once. A full queue drops the swap, recorded for a buy.
    pub(super) async fn copy_receive(&mut self, db: &Database, swap: LeaderSwap) {
        let (version, params) = self.copy.strategy.unzip();
        // A sale may be a leader's exit: it gets room up to twice the queue.
        let room = match swap.side {
            Side::Buy => SIGNAL_QUEUE,
            Side::Sell => 2 * SIGNAL_QUEUE,
        };
        if self.copy.pending.len() >= room {
            tracing::warn!("memecoin paper: copy queue full; swap dropped");
            if let (Side::Buy, Some(version)) = (swap.side, version) {
                record_queue_full(db, &swap, version).await;
            }
            return;
        }
        // A buy on top of a position we copy or shadow only moves the base
        // of its exit, so it is due at once, before any later sale.
        let on_top = self
            .copy
            .leaders
            .values()
            .any(|l| l.wallet == swap.wallet && l.mint == swap.mint)
            || self
                .copy
                .shadows
                .contains_key(&(swap.wallet.clone(), swap.mint.clone()));
        let now = Instant::now();
        let due = match swap.side {
            Side::Buy if !on_top => {
                let delay = params.unwrap_or_default().decision_delay_ms;
                let waited = OffsetDateTime::now_utc() - swap.detected_at;
                let waited = StdDuration::try_from(waited).unwrap_or_default();
                now + StdDuration::from_millis(delay).saturating_sub(waited)
            }
            _ => now,
        };
        self.copy.next_seq += 1;
        self.copy.pending.push_back(Pending {
            seq: self.copy.next_seq,
            due,
            swap,
            sold_by: None,
            attempts: 0,
        });
    }

    /// When the next received swap is due, after a failed run's backoff.
    pub(super) fn copy_due_at(&self) -> Option<Instant> {
        let due = self.copy.pending.iter().map(|p| p.due).min()?;
        Some(self.copy.retry_at.map_or(due, |retry| due.max(retry)))
    }

    /// Drop the due sales that concern nothing: no copy, no shadow and no
    /// earlier buy waiting of that leader and mint. They need no ledger.
    fn drop_idle_sales(&mut self) {
        let now = Instant::now();
        let state = &self.copy;
        let idle: Vec<u64> = state
            .pending
            .iter()
            .filter(|p| p.swap.side == Side::Sell && p.due <= now)
            .filter(|p| {
                let (wallet, mint) = (&p.swap.wallet, &p.swap.mint);
                !state
                    .leaders
                    .values()
                    .any(|l| l.wallet == *wallet && l.mint == *mint)
                    && !state.shadows.contains_key(&(wallet.clone(), mint.clone()))
                    && !state.pending.iter().any(|b| {
                        b.swap.side == Side::Buy
                            && b.seq < p.seq
                            && b.swap.wallet == *wallet
                            && b.swap.mint == *mint
                    })
            })
            .map(|p| p.seq)
            .collect();
        self.copy.pending.retain(|p| !idle.contains(&p.seq));
    }

    /// Back off after a failed run: 5 s, doubling up to 5 minutes.
    fn copy_failed(&mut self) {
        self.copy.failures = self.copy.failures.saturating_add(1);
        let step = RETRY_AFTER
            .saturating_mul(1 << self.copy.failures.min(7).saturating_sub(1))
            .min(RETRY_MAX);
        self.copy.retry_at = Some(Instant::now() + step);
    }

    /// Read what a copy run needs: the held trips, the ledger clock, the
    /// book, the strategies and their versions, the pause state, and the
    /// market of the held mints and `mints`.
    async fn copy_ledger(
        &mut self,
        db: &Database,
        source: &dyn MarketSource,
        mints: &[&str],
    ) -> Result<Ledger, &'static str> {
        let held = bounded("held trips", paper_store::load_held_trips(db)).await?;
        let stamp = Box::new(ledger_clock(db, &held).await?);
        let book = load_book(db).await;
        let strategies = bounded("strategies", paper_store::list_strategies(db)).await;
        let needed: BTreeSet<u32> = held
            .iter()
            .map(|t| t.strategy_version)
            .chain(strategies.iter().flatten().map(|s| s.active_version))
            .collect();
        self.load_versions(db, &needed).await?;
        // A stored pause latches; a failed read pauses this run only.
        let paused = match bounded("pause state", paper_store::control(db)).await {
            Ok(control) => {
                if control.paused {
                    self.handle.pause_now();
                }
                false
            }
            Err(_) => true,
        };
        let mut wanted: Vec<&str> = held.iter().map(|t| t.mint.as_str()).collect();
        wanted.extend(mints);
        wanted.sort_unstable();
        wanted.dedup();
        let mut stats = TickStats::default();
        let pairs = fetch_pairs(source, &wanted, &mut stats).await;
        let now = OffsetDateTime::now_utc();
        let marks = marks_of(&pairs, &wanted, now);
        Ok(Ledger {
            held,
            stamp,
            book,
            strategies,
            pairs,
            marks,
            paused,
            now,
        })
    }

    /// Handle the received swaps that are due, one at a time in the order
    /// received, each taken off the queue only when its turn comes, so a
    /// run cut short loses at most the swap in hand. No swap starts once
    /// [`RUN_BUDGET`] has passed; the rest wait for the next run. A failed
    /// run backs the next off, and its sale is tried again up to
    /// [`MAX_SALE_ATTEMPTS`] times.
    pub(super) async fn copy_run(
        &mut self,
        db: &Database,
        source: &dyn MarketSource,
        roll: &mut (dyn FnMut() -> Decimal + Send),
    ) -> Result<(), &'static str> {
        let started = Instant::now();
        if self.copy.retry_at.is_some_and(|at| started < at) {
            return Ok(());
        }
        self.drop_idle_sales();
        let due = |p: &Pending| p.due <= started;
        if !self.copy.pending.iter().any(due) {
            return Ok(());
        }
        let mints: Vec<String> = self
            .copy
            .pending
            .iter()
            .filter(|p| due(p))
            .map(|p| p.swap.mint.clone())
            .collect();
        let mints: Vec<&str> = mints.iter().map(String::as_str).collect();
        let ledger = tokio::time::timeout(LEDGER_TIMEOUT, self.copy_ledger(db, source, &mints));
        let mut ledger = match ledger.await {
            Ok(Ok(ledger)) => ledger,
            Ok(Err(error)) => {
                self.copy_failed();
                return Err(error);
            }
            Err(_) => {
                self.copy_failed();
                return Err("copy ledger read timed out");
            }
        };
        let p = &self.profile;
        let mut lim = limits(
            p,
            &self.versions,
            &ledger.strategies,
            &ledger.book,
            &ledger.held,
            &ledger.marks,
            ledger.now,
        );
        let copy = copy_strategy(p, &ledger.strategies, &self.versions);
        self.copy.strategy = copy.map(|c| (c.version, c.params));
        let mut env = Env {
            db,
            source,
            p,
            handle: &self.handle,
            versions: &self.versions,
            lim: &mut lim,
            copy,
            held: &mut ledger.held,
            pairs: &ledger.pairs,
            roll,
            stamp: &mut *ledger.stamp,
            rug: &mut self.rug,
            state: &mut self.copy,
            closed: HashSet::new(),
            paused: ledger.paused,
            book_ok: ledger.book.is_ok(),
        };
        let mut failed = None;
        while started.elapsed() < RUN_BUDGET {
            let next = env
                .state
                .pending
                .iter()
                .enumerate()
                .filter(|(_, p)| p.due <= started)
                .min_by_key(|(_, p)| p.seq)
                .map(|(i, _)| i);
            let Some(pending) = next.and_then(|i| env.state.pending.remove(i)) else {
                break;
            };
            let handled = match pending.swap.side {
                Side::Sell => {
                    let sale = on_sale(&mut env, &pending.swap, pending.seq);
                    tokio::time::timeout(SWAP_TIMEOUT, sale).await
                }
                Side::Buy => {
                    let buy = on_buy(&mut env, &pending.swap, pending.sold_by.as_ref());
                    tokio::time::timeout(SWAP_TIMEOUT, buy).await
                }
            };
            match handled {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    if pending.swap.side == Side::Sell && pending.attempts + 1 < MAX_SALE_ATTEMPTS {
                        env.state.pending.push_front(Pending {
                            attempts: pending.attempts + 1,
                            ..pending
                        });
                    }
                    failed = Some(error);
                    break;
                }
                Err(_) => {
                    tracing::warn!(mint = %pending.swap.mint, "memecoin paper: copy swap timed out")
                }
            }
        }
        publish_leaders(env.handle, env.state);
        match failed {
            Some(error) => {
                self.copy_failed();
                Err(error)
            }
            None => {
                self.copy.failures = 0;
                self.copy.retry_at = None;
                Ok(())
            }
        }
    }

    /// After each tick: learn the leaders of held copy positions not known
    /// yet (after a restart: a leader that holds nothing has sold out), and
    /// retry leader exits that did not fill.
    pub(super) async fn copy_after_tick(
        &mut self,
        db: &Database,
        source: &dyn MarketSource,
        roll: &mut (dyn FnMut() -> Decimal + Send),
    ) -> Result<(), &'static str> {
        let held = bounded("held trips", paper_store::load_held_trips(db)).await?;
        let open: HashSet<&str> = held.iter().map(|t| t.id.as_str()).collect();
        self.copy.leaders.retain(|id, _| open.contains(id.as_str()));
        self.copy.unmapped.retain(|id| open.contains(id.as_str()));
        let needed = held.iter().map(|t| t.strategy_version).collect();
        self.load_versions(db, &needed).await?;
        let copy_family = |version: u32| {
            matches!(
                self.versions.get(&version),
                Some(Version { rules: Rules::Config { config, .. }, .. }) if config.family == Family::Copy
            )
        };
        let unknown: Vec<&Trip> = held
            .iter()
            .filter(|t| copy_family(t.strategy_version) && !t.stuck)
            .filter(|t| {
                !self.copy.leaders.contains_key(&t.id) && !self.copy.unmapped.contains(&t.id)
            })
            .collect();
        if !unknown.is_empty() {
            let ids: Vec<&str> = unknown.iter().map(|t| t.id.as_str()).collect();
            let leaders: HashMap<String, store::TripLeader> =
                bounded("copy trips", store::trip_wallets(db, &ids))
                    .await?
                    .into_iter()
                    .map(|l| (l.trip_id.clone(), l))
                    .collect();
            let share = self
                .copy
                .strategy
                .map_or(CopyParams::default(), |(_, params)| params)
                .leader_exit_share_bps;
            for trip in unknown {
                let Some(leader) = leaders.get(&trip.id) else {
                    tracing::warn!(mint = %trip.mint, "memecoin paper: copy position without its leader; only code stops apply");
                    self.copy.unmapped.insert(trip.id.clone());
                    continue;
                };
                let wallet = &leader.wallet;
                let balance =
                    tokio::time::timeout(QUOTE_TIMEOUT, source.owner_balance(wallet, &trip.mint))
                        .await;
                let Ok(Ok(balance)) = balance else {
                    tracing::warn!(mint = %trip.mint, "memecoin paper: copy leader's balance not read; retried next tick");
                    continue;
                };
                let balance = u128::from(balance);
                // What the leader held right after the buy we copied, from
                // that transaction: sales while Core was down still count.
                let entry = source.swap(&leader.leader_signature, Some(wallet));
                let held_then = match tokio::time::timeout(QUOTE_TIMEOUT, entry).await {
                    Ok(Ok(TxSwap::Swap(_, event))) => Some(event.token_after),
                    // Not there (any more), or not a swap: the balance alone.
                    Ok(Ok(TxSwap::Missing | TxSwap::NotSwap)) => None,
                    _ => {
                        tracing::warn!(mint = %trip.mint, "memecoin paper: copied buy not read; retried next tick");
                        continue;
                    }
                };
                let (base, out) = match held_then {
                    Some(base) => (base.max(balance), leader_out(balance, base, share)),
                    None => (balance, balance == 0),
                };
                self.copy.leaders.insert(
                    trip.id.clone(),
                    Leader {
                        wallet: wallet.clone(),
                        mint: trip.mint.clone(),
                        slot: leader.slot,
                        decimals: None,
                        base,
                        exit_due: out,
                        exit_swap: None,
                    },
                );
            }
        }
        let exits: Vec<String> = self
            .copy
            .leaders
            .iter()
            .filter(|(_, l)| l.exit_due)
            .map(|(id, _)| id.clone())
            .collect();
        if !exits.is_empty() {
            let mut ledger = self.copy_ledger(db, source, &[]).await?;
            let p = &self.profile;
            let mut lim = limits(
                p,
                &self.versions,
                &ledger.strategies,
                &ledger.book,
                &ledger.held,
                &ledger.marks,
                ledger.now,
            );
            let copy = copy_strategy(p, &ledger.strategies, &self.versions);
            let mut env = Env {
                db,
                source,
                p,
                handle: &self.handle,
                versions: &self.versions,
                lim: &mut lim,
                copy,
                held: &mut ledger.held,
                pairs: &ledger.pairs,
                roll,
                stamp: &mut *ledger.stamp,
                rug: &mut self.rug,
                state: &mut self.copy,
                closed: HashSet::new(),
                paused: ledger.paused,
                book_ok: ledger.book.is_ok(),
            };
            let started = Instant::now();
            for id in exits {
                if started.elapsed() >= RUN_BUDGET {
                    break;
                }
                match tokio::time::timeout(SWAP_TIMEOUT, leader_exit(&mut env, &id)).await {
                    Ok(result) => result?,
                    Err(_) => tracing::warn!("memecoin paper: copy exit timed out"),
                }
            }
        }
        publish_leaders(&self.handle, &self.copy);
        Ok(())
    }
}

/// What the paper loop takes turns on; a trait so the order can be tested.
#[async_trait::async_trait]
pub(super) trait Turns: Send {
    /// A tick and the copy work after it.
    async fn tick(&mut self);
    /// One copy run.
    async fn copy(&mut self);
    fn copy_due_at(&self) -> Option<Instant>;
    async fn receive(&mut self, swap: LeaderSwap);
}

/// The paper loop: ticks come first when due, and a copy run that is due
/// runs right after a tick, so a tick waits at most one copy run and a due
/// copy swap at most one tick. Ticks and copy runs never overlap: the
/// ledger has a single writer.
pub(super) async fn take_turns(
    turns: &mut dyn Turns,
    interval: &mut tokio::time::Interval,
    rx: &mut tokio::sync::mpsc::Receiver<LeaderSwap>,
) {
    loop {
        // Swaps received while a tick or copy run was busy are queued
        // first, so they never wait behind the next tick.
        while let Ok(swap) = rx.try_recv() {
            turns.receive(swap).await;
        }
        let due = turns.copy_due_at();
        tokio::select! {
            biased;
            _ = interval.tick() => {
                turns.tick().await;
                if turns.copy_due_at().is_some_and(|at| at <= Instant::now()) {
                    turns.copy().await;
                }
            }
            Some(swap) = rx.recv() => turns.receive(swap).await,
            _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                turns.copy().await;
            }
        }
    }
}

/// Tell the follower which leaders hold our positions.
fn publish_leaders(handle: &PaperHandle, state: &CopyState) {
    let leaders = state.leaders.values().map(|l| l.wallet.clone()).collect();
    handle.copy.set_held_leaders(leaders);
}

/// Mark the waiting buys of `sale`'s leader and mint received before it
/// (`seq`; so made before it) that it sold out of.
fn mark_out<'p>(
    pending: impl Iterator<Item = &'p mut Pending>,
    sale: &LeaderSwap,
    seq: u64,
    share_bps: u32,
) {
    for p in pending.filter(|p| {
        p.swap.side == Side::Buy
            && p.seq < seq
            && p.swap.wallet == sale.wallet
            && p.swap.mint == sale.mint
    }) {
        if p.sold_by.is_none() && leader_out(sale.held_after, p.swap.held_after, share_bps) {
            p.sold_by = Some(sale.clone());
        }
    }
}

/// A leader's sale: exit our copy when it sold out, close its shadow, and
/// mark its buys we have not filled yet.
async fn on_sale(env: &mut Env<'_, '_>, sale: &LeaderSwap, seq: u64) -> Result<(), &'static str> {
    let share = env.share_bps();
    let ours: Vec<String> = env
        .state
        .leaders
        .iter()
        .filter(|(_, l)| l.wallet == sale.wallet && l.mint == sale.mint && !l.exit_due)
        .map(|(id, _)| id.clone())
        .collect();
    for id in ours {
        let Some(leader) = env.state.leaders.get_mut(&id) else {
            continue;
        };
        // A sale from before the buy we copied is not its exit. Slots, not
        // block times against our clock: those are whole seconds and
        // clocks drift.
        if sale.slot < leader.slot {
            continue;
        }
        if leader_out(sale.held_after, leader.base, share) {
            leader.exit_due = true;
            leader.exit_swap = Some(sale.clone());
            leader.decimals = Some(sale.decimals);
            leader_exit(env, &id).await?;
        }
    }
    let key = (sale.wallet.clone(), sale.mint.clone());
    if let Some(shadow) = env.state.shadows.get(&key).cloned() {
        if leader_out(sale.held_after, shadow.base, share) {
            env.state.shadows.remove(&key);
            shadow_exit(env, sale, &shadow).await;
        }
    }
    mark_out(env.state.pending.iter_mut(), sale, seq, share);
    Ok(())
}

/// Sell a probation copy at a fresh quote, recorded as `shadow`.
async fn shadow_exit(env: &mut Env<'_, '_>, sale: &LeaderSwap, shadow: &Shadow) {
    let Some(raw) = raw_amount(shadow.tokens, shadow.decimals) else {
        return;
    };
    let quote = tokio::time::timeout(QUOTE_TIMEOUT, env.source.sell_quote(&sale.mint, raw)).await;
    let Ok(Ok(Some(usd))) = quote else {
        tracing::info!(mint = %sale.mint, "memecoin paper: shadow exit not quoted");
        return;
    };
    // A shadow assumes the attempt lands; only the quote and fees count.
    let priced = paper::sell_at_quote(
        shadow.tokens,
        usd,
        shadow.exit_slippage_bps,
        &env.p.costs,
        LANDS,
    );
    if let Some((_, price)) = priced {
        let fill = Some((OffsetDateTime::now_utc(), price));
        env.record(sale, shadow.version, fill, Outcome::Shadow)
            .await;
    }
}

/// Exit a held copy position whose leader sold out, at a fresh quote.
/// Without a quote it waits for the next try; without a route, or when the
/// attempt fails, it counts a failed exit like any other.
async fn leader_exit(env: &mut Env<'_, '_>, trip_id: &str) -> Result<(), &'static str> {
    let Some(leader) = env.state.leaders.get(trip_id).cloned() else {
        return Ok(());
    };
    let Some(index) = env
        .held
        .iter()
        .position(|t| t.id == trip_id && t.close.is_none() && !t.stuck)
    else {
        env.state.leaders.remove(trip_id);
        return Ok(());
    };
    let (mint, tokens, version) = {
        let trip = &env.held[index];
        (trip.mint.clone(), trip.tokens, trip.strategy_version)
    };
    let decimals = match leader.decimals {
        Some(decimals) => decimals,
        None => match tokio::time::timeout(QUOTE_TIMEOUT, env.source.launch(&mint)).await {
            Ok(Ok(launch)) => launch.decimals,
            _ => return Ok(()),
        },
    };
    let Some(raw) = raw_amount(tokens, decimals) else {
        return Ok(());
    };
    let quote = tokio::time::timeout(QUOTE_TIMEOUT, env.source.sell_quote(&mint, raw)).await;
    let fill = match quote {
        Ok(Ok(Some(usd))) => {
            let slippage = exit_slippage_bps(env.versions, version);
            paper::sell_at_quote(tokens, usd, slippage, &env.p.costs, (env.roll)())
        }
        Ok(Ok(None)) => None,
        _ => return Ok(()),
    };
    let trip = &mut env.held[index];
    match fill {
        Some((
            Fill::Filled {
                amount_out,
                fees_usd,
            },
            price,
        )) => {
            let net_pnl_usd = amount_out
                .checked_sub(fees_usd)
                .and_then(|v| v.checked_sub(trip.cost_usd))
                .ok_or("paper exit overflow")?;
            let close = TripClose {
                closed_at: (env.stamp)(),
                usd_out: amount_out,
                exit_fees_usd: fees_usd,
                net_pnl_usd,
                exit_reason: "leader_exit",
            };
            if !bounded(
                "close trip",
                paper_store::close_trip(env.db, &trip.id, &close),
            )
            .await?
            {
                return Err("paper trip was not open");
            }
            trip.close = Some(close.clone());
            env.lim.open = env.lim.open.saturating_sub(1);
            env.closed.insert(mint.clone());
            env.state.leaders.remove(trip_id);
            if let Some(sale) = &leader.exit_swap {
                let outcome = Outcome::Entered {
                    trip_id: trip_id.to_owned(),
                };
                env.record(sale, version, Some((close.closed_at, price)), outcome)
                    .await;
            }
        }
        failed => {
            if let Some((Fill::Failed { fees_usd }, _)) = failed {
                let cost = paper_store::add_cost(
                    env.db,
                    CostKind::FailedTx,
                    version,
                    fees_usd,
                    (env.stamp)(),
                );
                bounded("add cost", cost).await?;
            }
            let failure =
                paper_store::record_exit_failure(env.db, trip_id, super::EXIT_FAILURE_CAP);
            let stuck = bounded("exit failure", failure)
                .await?
                .ok_or("paper trip was not open")?;
            let trip = &mut env.held[index];
            trip.exit_failures += 1;
            if stuck {
                trip.stuck = true;
                env.state.leaders.remove(trip_id);
                tracing::warn!(%mint, "memecoin paper position stuck; exits stopped");
            }
        }
    }
    Ok(())
}

/// A full entry observation of `mint`, taken now, and its hard filter and
/// rug checks. `None` when it is rejected or not read.
async fn checked_snapshot(
    env: &mut Env<'_, '_>,
    mint: &str,
    rules: &FilterRules,
) -> Option<jarvis_onchain::types::TokenSnapshot> {
    let now = OffsetDateTime::now_utc();
    let pair = main_pair(env.pairs, mint)?;
    let observe = env.source.entry_snapshot(pair, env.p.max_position_usd, now);
    let snapshot = match tokio::time::timeout(OBSERVE_TIMEOUT, observe).await {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(error)) => {
            tracing::warn!(%error, %mint, "memecoin paper: copied mint not observed");
            return None;
        }
        Err(_) => return None,
    };
    let at = OffsetDateTime::now_utc();
    if let Verdict::Reject(_) = filter::check(&snapshot, rules, &BTreeSet::new(), at) {
        return None;
    }
    let deadline = Instant::now() + RUG_TIMEOUT;
    let rejected = env
        .rug
        .entry_reject(env.source, mint, env.p.bundle_check, at, deadline)
        .await;
    rejected.is_none().then_some(snapshot)
}

/// A leader's buy: a paper copy for a followed wallet, a shadow for one on
/// probation, each only past every check.
async fn on_buy(
    env: &mut Env<'_, '_>,
    buy: &LeaderSwap,
    sold_by: Option<&LeaderSwap>,
) -> Result<(), &'static str> {
    // A wallet the owner just enabled again is on probation, whatever the
    // follower read when it polled this buy.
    let reprobation;
    let buy = if !buy.probation && env.handle.copy.on_reprobation(&buy.wallet) {
        reprobation = LeaderSwap {
            probation: true,
            ..buy.clone()
        };
        &reprobation
    } else {
        buy
    };
    // Forget leaders of positions closed since (by a code stop).
    let open: HashSet<&str> = env
        .held
        .iter()
        .filter(|t| t.close.is_none())
        .map(|t| t.id.as_str())
        .collect();
    env.state.leaders.retain(|id, _| open.contains(id.as_str()));
    // A buy on top of a position we copy moves the base of its exit, unless
    // the leader has sold out since: then the copy exits after the next
    // tick, and that sale is recorded as its exit.
    if let Some(leader) = env
        .state
        .leaders
        .values_mut()
        .find(|l| l.wallet == buy.wallet && l.mint == buy.mint && !l.exit_due)
    {
        match sold_by {
            Some(sale) => {
                leader.exit_due = true;
                leader.exit_swap = Some(sale.clone());
                leader.decimals = Some(sale.decimals);
            }
            None => leader.base = buy.held_after,
        }
        return Ok(());
    }
    let key = (buy.wallet.clone(), buy.mint.clone());
    if buy.probation {
        if let Some(shadow) = env.state.shadows.get_mut(&key) {
            shadow.base = buy.held_after;
            return Ok(());
        }
    } else {
        // Followed since its shadow opened: the shadow is over.
        env.state.shadows.remove(&key);
    }
    let Some(copy) = env.copy else {
        tracing::warn!("memecoin paper: a copy signal without a copy strategy");
        return Ok(());
    };
    let max_age =
        time::Duration::seconds(i64::try_from(copy.params.max_signal_age_secs).unwrap_or(0));
    let delay =
        time::Duration::milliseconds(i64::try_from(copy.params.decision_delay_ms).unwrap_or(0));
    let skip = if sold_by.is_some() {
        Some(SkipReason::LeaderAlreadyOut)
    } else if buy.exits_only || env.handle.copy.disabled(&buy.wallet) {
        Some(SkipReason::Disabled)
    } else if buy.detected_at - buy.leader_at > max_age
        // Waited too long for its turn as well.
        || OffsetDateTime::now_utc() - buy.leader_at > max_age + delay
    {
        Some(SkipReason::Stale)
    } else if buy.lamports < u128::from(copy.params.min_leader_buy_lamports) {
        Some(SkipReason::SmallLeader)
    } else if buy.probation {
        None
    } else if !copy.enabled || env.handle.disabled(copy.id) {
        Some(SkipReason::Disabled)
    } else if env.paused() {
        Some(SkipReason::Paused)
    } else if !env.book_ok
        || env.lim.open >= env.p.max_open_positions
        || env
            .held
            .iter()
            .any(|t| t.close.is_none() && t.mint == buy.mint)
        || env.closed.contains(&buy.mint)
        || !env
            .lim
            .caps
            .allow(copy.id, copy.config, &buy.mint, OffsetDateTime::now_utc())
    {
        Some(SkipReason::Caps)
    } else {
        None
    };
    if let Some(reason) = skip {
        env.record(buy, copy.version, None, Outcome::Skipped(reason))
            .await;
        return Ok(());
    }
    let Some(snapshot) = checked_snapshot(env, &buy.mint, copy.filter).await else {
        env.record(
            buy,
            copy.version,
            None,
            Outcome::Skipped(SkipReason::Filter),
        )
        .await;
        return Ok(());
    };
    let size = copy
        .config
        .entry_size(snapshot.liquidity_usd, env.p.max_position_usd);
    let size = match size {
        Some(size) if buy.probation => Some(size),
        Some(size) => risk_capped(
            copy.config,
            size,
            env.p,
            env.lim.equity_usd,
            env.lim.open_risk_usd,
        )
        .ok(),
        None => None,
    };
    let Some(size) = size else {
        env.record(buy, copy.version, None, Outcome::Skipped(SkipReason::Caps))
            .await;
        return Ok(());
    };
    // The fill: a fresh Jupiter quote for the size, now that the decision
    // delay has passed.
    let usdc = raw_amount(size, USDC_DECIMALS).unwrap_or(0);
    let quote = tokio::time::timeout(QUOTE_TIMEOUT, env.source.buy_quote(&buy.mint, usdc)).await;
    let tokens = match quote {
        Ok(Ok(Some(raw))) => whole(u128::from(raw), buy.decimals),
        _ => None,
    };
    // A shadow assumes the attempt lands.
    let roll = if buy.probation { LANDS } else { (env.roll)() };
    let priced = tokens.and_then(|tokens| {
        paper::buy_at_quote(
            size,
            tokens,
            copy.config.entry_slippage_bps,
            &env.p.costs,
            roll,
        )
    });
    let Some((fill, price)) = priced else {
        env.record(
            buy,
            copy.version,
            None,
            Outcome::Skipped(SkipReason::Filter),
        )
        .await;
        return Ok(());
    };
    let quoted = Some((OffsetDateTime::now_utc(), price));
    let lateness = paper::lateness_bps(Side::Buy, price, buy.price_usd);
    if lateness.is_none_or(|bps| bps > i64::from(copy.params.max_chase_bps)) {
        env.record(
            buy,
            copy.version,
            quoted,
            Outcome::Skipped(SkipReason::PriceRan),
        )
        .await;
        return Ok(());
    }
    if buy.probation {
        if let Fill::Filled { amount_out, .. } = fill {
            if env.state.shadows.len() >= MAX_SHADOWS {
                let oldest = env
                    .state
                    .shadows
                    .iter()
                    .min_by_key(|(_, shadow)| shadow.opened)
                    .map(|(key, _)| key.clone());
                if let Some(key) = oldest {
                    env.state.shadows.remove(&key);
                }
            }
            env.state.shadows.insert(
                (buy.wallet.clone(), buy.mint.clone()),
                Shadow {
                    opened: Instant::now(),
                    tokens: amount_out,
                    base: buy.held_after,
                    decimals: buy.decimals,
                    version: copy.version,
                    exit_slippage_bps: exit_slippage_bps(env.versions, copy.version),
                },
            );
        }
        env.record(buy, copy.version, quoted, Outcome::Shadow).await;
        return Ok(());
    }
    // The kill switches again, right before the fill.
    if env.paused() || env.handle.disabled(copy.id) || env.handle.copy.disabled(&buy.wallet) {
        let reason = if env.paused() {
            SkipReason::Paused
        } else {
            SkipReason::Disabled
        };
        env.record(buy, copy.version, None, Outcome::Skipped(reason))
            .await;
        return Ok(());
    }
    match fill {
        Fill::Filled {
            amount_out,
            fees_usd,
        } => {
            let cost_usd = size.checked_add(fees_usd).ok_or("paper entry overflow")?;
            let trip = Trip {
                id: uuid::Uuid::now_v7().to_string(),
                mint: buy.mint.clone(),
                strategy_version: copy.version,
                tokens: amount_out,
                cost_usd,
                entry_liquidity_usd: snapshot.liquidity_usd,
                opened_at: (env.stamp)(),
                exit_failures: 0,
                stuck: false,
                peak_value_usd: None,
                close: None,
            };
            bounded("open trip", paper_store::open_trip(env.db, &trip)).await?;
            env.lim.open_risk_usd = env.lim.open_risk_usd.and_then(|risk| {
                risk.checked_add(jarvis_onchain::config::loss_at_stop(
                    Some(copy.config),
                    cost_usd,
                    &env.p.costs,
                )?)
            });
            env.lim.open += 1;
            env.lim.caps.entered(copy.id);
            env.state.leaders.insert(
                trip.id.clone(),
                Leader {
                    wallet: buy.wallet.clone(),
                    mint: buy.mint.clone(),
                    slot: buy.slot,
                    decimals: Some(buy.decimals),
                    base: buy.held_after,
                    exit_due: false,
                    exit_swap: None,
                },
            );
            let outcome = Outcome::Entered {
                trip_id: trip.id.clone(),
            };
            let fill = Some((trip.opened_at, price));
            env.held.push(trip);
            env.record(buy, copy.version, fill, outcome).await;
        }
        Fill::Failed { fees_usd } => {
            // ponytail: a failed attempt has no 0026 outcome, so it leaves
            // only its cost; add a reason if failed copies need counting.
            let cost = paper_store::add_cost(
                env.db,
                CostKind::FailedTx,
                copy.version,
                fees_usd,
                (env.stamp)(),
            );
            bounded("add cost", cost).await?;
            tracing::info!(mint = %buy.mint, "memecoin paper: copy entry attempt failed");
        }
    }
    Ok(())
}

/// Record a buy the full queue dropped.
async fn record_queue_full(db: &Database, swap: &LeaderSwap, version: u32) {
    let signal = Signal {
        id: uuid::Uuid::now_v7().to_string(),
        wallet: swap.wallet.clone(),
        mint: swap.mint.clone(),
        side: swap.side,
        leader_signature: swap.signature.clone(),
        slot: swap.slot,
        leader_at: swap.leader_at,
        detected_at: swap.detected_at,
        fill_at: None,
        leader_price_usd: swap.price_usd,
        our_price_usd: None,
        lateness_bps: None,
        outcome: Outcome::Skipped(SkipReason::QueueFull),
        strategy_version: version,
    };
    let _ = bounded("copy signal", store::insert_signal(db, &signal)).await;
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Arc;

    use async_trait::async_trait;
    use jarvis_market_data::launch::{Creator, Launch};
    use jarvis_market_data::MarketDataError;
    use jarvis_onchain::copy::{WalletSource, WalletStatus};
    use jarvis_onchain::types::{LpStatus, TokenSnapshot};
    use time::Duration;

    use super::super::profile::tests::fixture_json;
    use super::super::{
        pair_snapshot, seed_strategies, start, StartConfig, STRATEGY_VERSION_FLOOR, USDC_MINT,
    };
    use super::*;

    const WALLET: &str = "6pKzXHu1bVW9QY2HzVYtBVAp8fyhv7AjSoq2N3gX2LpQ";
    const MINT_A: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
    const MINT_B: &str = "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN";

    fn d(value: &str) -> Decimal {
        Decimal::from_str(value).unwrap()
    }

    fn event(side: swaps::Side, quote: Quote, quote_amount: u128, after: u128) -> SwapEvent {
        SwapEvent {
            signature: "5".repeat(87),
            slot: 7,
            block_time: Some(1_700_000_000),
            mint: MINT_A.into(),
            side,
            token_amount: 2_000_000,
            token_decimals: 6,
            quote,
            quote_amount,
            token_after: after,
            fee_lamports: 5_000,
        }
    }

    #[test]
    fn leader_swaps_are_priced_in_usd_and_lamports() {
        let at = OffsetDateTime::from_unix_timestamp(1_700_000_003).unwrap();
        // 1 SOL for 2 tokens at $150 a SOL.
        let buy = event(swaps::Side::Buy, Quote::Sol, 1_000_000_000, 5_000_000);
        let swap = LeaderSwap::new(WALLET, false, &buy, Some(d("150")), at).unwrap();
        assert_eq!(swap.price_usd, d("75"));
        assert_eq!(swap.lamports, 1_000_000_000);
        assert_eq!(swap.held_after, 5_000_000);
        assert_eq!(swap.side, Side::Buy);
        assert_eq!(swap.detected_at - swap.leader_at, Duration::seconds(3));
        // No block time: not read. No SOL price: unpriced, size kept.
        let mut timeless = buy.clone();
        timeless.block_time = None;
        assert!(LeaderSwap::new(WALLET, false, &timeless, Some(d("150")), at).is_none());
        let unpriced = LeaderSwap::new(WALLET, false, &buy, None, at).unwrap();
        assert_eq!(
            (unpriced.price_usd, unpriced.lamports),
            (Decimal::ZERO, 1_000_000_000)
        );
        // Only SOL-quoted swaps are scored.
        assert!(scored_swap(&buy).is_some_and(|s| s.lamports == 1_000_000_000));
        let usdc = event(swaps::Side::Buy, Quote::Usdc, 1_000_000, 5_000_000);
        assert!(scored_swap(&usdc).is_none());
    }

    #[test]
    fn the_exit_base_is_the_whole_holding_after_the_last_buy() {
        // Held 1,000, bought 1,000: the base is 2,000, not the 1,000 bought.
        assert!(!leader_out(1_400, 2_000, 5_000));
        assert!(leader_out(1_000, 2_000, 5_000));
        assert!(leader_out(1_800, 2_000, 1_000));
        assert!(leader_out(0, 0, 5_000));
        // A sale marks only that leader's buys of the mint.
        let at = OffsetDateTime::from_unix_timestamp(1_700_000_003).unwrap();
        let buy = LeaderSwap::new(
            WALLET,
            false,
            &event(swaps::Side::Buy, Quote::Sol, 1_000_000_000, 2_000),
            Some(d("150")),
            at,
        )
        .unwrap();
        let mut sale = buy.clone();
        sale.side = Side::Sell;
        sale.held_after = 900;
        let mut other = buy.clone();
        other.wallet = MINT_B.into();
        // Received: buy (1), other wallet (2), the sale (3), a buy after it (4).
        let mut pending: Vec<Pending> = [(1, buy.clone()), (2, other), (4, buy)]
            .into_iter()
            .map(|(seq, swap)| Pending {
                seq,
                due: Instant::now(),
                swap,
                sold_by: None,
                attempts: 0,
            })
            .collect();
        mark_out(pending.iter_mut(), &sale, 3, 5_000);
        let out: Vec<bool> = pending.iter().map(|p| p.sold_by.is_some()).collect();
        assert_eq!(out, [true, false, false]);
        assert_eq!(pending[0].sold_by.as_ref(), Some(&sale));
        // The first sale that sold out of it is kept.
        let mut later = sale.clone();
        later.held_after = 0;
        mark_out(pending.iter_mut(), &later, 5, 5_000);
        assert_eq!(pending[0].sold_by.as_ref(), Some(&sale));
    }

    #[test]
    fn the_copy_seed_validates_under_the_hard_filters() {
        let profile = PaperProfile::parse(&fixture_json().to_string()).unwrap();
        let filter = copy_seed().validate(&profile.rules).unwrap();
        assert_eq!(filter.min_liquidity_usd, Decimal::from(50_000));
        assert!(filter.min_pool_age >= Duration::hours(1));
        assert!(!copy_seed().entry_signal(
            &jarvis_onchain::signals::Series {
                pool_created_at: OffsetDateTime::UNIX_EPOCH,
                points: Vec::new(),
            },
            OffsetDateTime::now_utc()
        ));
    }

    /// Records the order of turns; each copy run and tick takes time.
    struct Recorder {
        log: Vec<(&'static str, Instant)>,
        copy_takes: StdDuration,
        received: usize,
    }

    #[async_trait]
    impl Turns for Recorder {
        async fn tick(&mut self) {
            self.log.push(("tick", Instant::now()));
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }

        async fn copy(&mut self) {
            self.log.push(("copy", Instant::now()));
            tokio::time::sleep(self.copy_takes).await;
        }

        /// A copy swap is always due.
        fn copy_due_at(&self) -> Option<Instant> {
            Some(Instant::now())
        }

        async fn receive(&mut self, _: LeaderSwap) {
            self.received += 1;
        }
    }

    #[tokio::test]
    async fn ticks_and_copy_runs_take_turns() {
        let ms = StdDuration::from_millis;
        let mut turns = Recorder {
            log: Vec::new(),
            copy_takes: ms(100),
            received: 0,
        };
        let mut interval = tokio::time::interval_at(Instant::now() + ms(200), ms(200));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let sale = swap(MINT_A, Side::Sell, "0.001", 1, 0, 0);
        for _ in 0..3 {
            tx.try_send(sale.clone()).unwrap();
        }
        let run = take_turns(&mut turns, &mut interval, &mut rx);
        let _ = tokio::time::timeout(ms(2_000), run).await;
        let ticks: Vec<Instant> = turns
            .log
            .iter()
            .filter(|(what, _)| *what == "tick")
            .map(|(_, at)| *at)
            .collect();
        // Copy work, always due, never holds a tick back by more than one
        // run (100 ms; the rest is slack for a slow machine).
        assert!(ticks.len() >= 4, "{} ticks", ticks.len());
        assert!(ticks.windows(2).all(|w| w[1] - w[0] <= ms(200 + 100 + 250)));
        assert_eq!(turns.received, 3);
        // A due copy run follows each tick at once.
        for (i, (what, _)) in turns.log.iter().enumerate() {
            if *what == "tick" {
                if let Some((next, _)) = turns.log.get(i + 1) {
                    assert_eq!(*next, "copy");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_buy_on_top_of_a_copied_position_is_due_at_once() {
        let profile = copy_profile(|_| ());
        let mut task = PaperTask::new(profile, Arc::new(PaperHandle::new(true)));
        task.copy.leaders.insert(
            "t1".into(),
            Leader {
                wallet: WALLET.into(),
                mint: MINT_A.into(),
                slot: 1,
                decimals: Some(6),
                base: 100,
                exit_due: false,
                exit_swap: None,
            },
        );
        let db = Database::init();
        task.copy_receive(&db, swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 0))
            .await;
        task.copy_receive(&db, swap(MINT_B, Side::Buy, "0.001", 1, 1_000, 0))
            .await;
        let now = Instant::now();
        let due: Vec<bool> = task.copy.pending.iter().map(|p| p.due <= now).collect();
        assert_eq!(due, [true, false]);
        // A sale that concerns nothing is dropped without the ledger.
        task.copy.pending.pop_front();
        task.copy_receive(&db, swap(MINT_B, Side::Sell, "0.001", 1, 0, 0))
            .await;
        task.copy_receive(&db, swap(MINT_A, Side::Sell, "0.001", 1, 0, 0))
            .await;
        let mut other = swap(MINT_A, Side::Sell, "0.001", 1, 0, 0);
        other.wallet = MINT_B.into();
        task.copy_receive(&db, other).await;
        task.drop_idle_sales();
        let left: Vec<(Side, &str)> = task
            .copy
            .pending
            .iter()
            .map(|p| (p.swap.side, p.swap.mint.as_str()))
            .collect();
        assert_eq!(
            left,
            [
                (Side::Buy, MINT_B),
                (Side::Sell, MINT_B),
                (Side::Sell, MINT_A)
            ]
        );
    }

    #[test]
    fn failed_runs_back_off_up_to_five_minutes() {
        let mut task = PaperTask::new(copy_profile(|_| ()), Arc::new(PaperHandle::new(true)));
        task.copy.pending.push_back(Pending {
            seq: 1,
            due: Instant::now(),
            swap: swap(MINT_A, Side::Sell, "0.001", 1, 0, 0),
            sold_by: None,
            attempts: 0,
        });
        let mut steps = Vec::new();
        for _ in 0..10 {
            task.copy_failed();
            let wait = task.copy_due_at().unwrap() - Instant::now();
            steps.push(wait.as_secs_f64().round() as u64);
        }
        assert_eq!(steps[..4], [5, 10, 20, 40]);
        assert_eq!(*steps.last().unwrap(), 300);
    }

    /// Pools old and deep enough for the copy filter, LP burned. Buy and
    /// sell quotes at a price per mint; leader balances per mint.
    struct CopyMarket {
        prices: Mutex<HashMap<String, Decimal>>,
        quotes: Mutex<HashMap<String, Decimal>>,
        balances: Mutex<HashMap<String, u64>>,
        /// What the leader held after each of its transactions, by signature.
        entries: Mutex<HashMap<String, u128>>,
        /// Observations hang.
        hang: Mutex<bool>,
        /// Transaction reads fail.
        swap_fails: Mutex<bool>,
    }

    impl CopyMarket {
        fn new() -> Self {
            let prices: HashMap<String, Decimal> = [(MINT_A, d("0.001")), (MINT_B, d("0.001"))]
                .into_iter()
                .map(|(m, p)| (m.to_owned(), p))
                .collect();
            Self {
                quotes: Mutex::new(prices.clone()),
                prices: Mutex::new(prices),
                balances: Mutex::new(HashMap::new()),
                entries: Mutex::new(HashMap::new()),
                hang: Mutex::new(false),
                swap_fails: Mutex::new(false),
            }
        }

        fn quote(&self, mint: &str, price: &str) {
            self.quotes.lock().unwrap().insert(mint.into(), d(price));
        }
    }

    #[async_trait]
    impl MarketSource for CopyMarket {
        async fn pairs(&self, mints: &[&str]) -> Result<Vec<Pair>, MarketDataError> {
            let prices = self.prices.lock().unwrap();
            Ok(mints
                .iter()
                .filter_map(|m| {
                    let price = prices.get(*m)?;
                    serde_json::from_value(serde_json::json!({
                        "chainId": "solana", "dexId": "raydium", "pairAddress": format!("pool-{m}"),
                        "baseToken": {"address": m}, "quoteToken": {"address": USDC_MINT},
                        "priceUsd": price.to_string(), "liquidity": {"usd": "100000"},
                        "pairCreatedAt": (OffsetDateTime::now_utc() - Duration::days(3)).unix_timestamp() * 1000,
                    }))
                    .ok()
                })
                .collect())
        }

        async fn entry_snapshot(
            &self,
            pair: &Pair,
            _sell_usd: Decimal,
            now: OffsetDateTime,
        ) -> Result<TokenSnapshot, MarketDataError> {
            if *self.hang.lock().unwrap() {
                tokio::time::sleep(StdDuration::from_secs(60)).await;
            }
            let mut s = pair_snapshot(pair, now).ok_or(MarketDataError::NotFound("pair"))?;
            s.mint_authority_revoked = true;
            s.freeze_authority_revoked = true;
            s.top_holders_share = d("0.1");
            s.sell_impact_bps = Some(50);
            s.lp = LpStatus::Burned;
            Ok(s)
        }

        async fn launch(&self, _: &str) -> Result<Launch, MarketDataError> {
            Ok(Launch {
                supply: 1_000_000_000_000_000,
                decimals: 6,
            })
        }

        async fn creator(&self, _: &str) -> Result<Creator, MarketDataError> {
            Ok(Creator::NotPump)
        }

        async fn owner_balance(&self, _: &str, mint: &str) -> Result<u64, MarketDataError> {
            Ok(self
                .balances
                .lock()
                .unwrap()
                .get(mint)
                .copied()
                .unwrap_or(0))
        }

        async fn buy_quote(&self, mint: &str, usdc: u64) -> Result<Option<u64>, MarketDataError> {
            let price = self.quotes.lock().unwrap()[mint];
            let tokens = Decimal::new(i64::try_from(usdc).unwrap(), 6) / price;
            Ok(raw_amount(tokens, 6))
        }

        async fn sell_quote(
            &self,
            mint: &str,
            amount: u64,
        ) -> Result<Option<Decimal>, MarketDataError> {
            let price = self.quotes.lock().unwrap()[mint];
            Ok(Some(
                Decimal::new(i64::try_from(amount).unwrap(), 6) * price,
            ))
        }

        async fn swap(
            &self,
            signature: &str,
            wallet: Option<&str>,
        ) -> Result<TxSwap, MarketDataError> {
            if *self.swap_fails.lock().unwrap() {
                return Err(MarketDataError::NotFound("transaction"));
            }
            let Some(after) = self.entries.lock().unwrap().get(signature).copied() else {
                return Ok(TxSwap::Missing);
            };
            let mut buy = event(swaps::Side::Buy, Quote::Sol, 1_000_000_000, after);
            buy.signature = signature.into();
            Ok(TxSwap::Swap(wallet.unwrap_or(WALLET).into(), buy))
        }
    }

    async fn connect() -> Result<Database, Box<dyn std::error::Error>> {
        use surrealdb::{engine::remote::ws::Ws, opt::auth::Root, Surreal};
        let db = Surreal::new::<Ws>(std::env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
        db.signin(Root {
            username: std::env::var("JARVIS_SURREAL_TEST_USER")?,
            password: std::env::var("JARVIS_SURREAL_TEST_PASS")?,
        })
        .await?;
        jarvis_store::testing::use_scratch(
            &db,
            format!("memecoin_copy_{}", uuid::Uuid::now_v7().simple()),
            "core",
        )
        .await?;
        jarvis_store::apply_baseline_schema(&db).await?;
        Ok(db)
    }

    fn copy_profile(edit: impl FnOnce(&mut serde_json::Value)) -> PaperProfile {
        let mut json = fixture_json();
        json["copy"] = serde_json::json!({});
        json["max_open_positions"] = 4.into();
        edit(&mut json);
        PaperProfile::parse(&json.to_string()).unwrap()
    }

    /// The seeds, the copy strategy enabled, and `WALLET` followed. Returns
    /// the copy strategy's version.
    async fn following(
        db: &Database,
        profile: &PaperProfile,
        status: WalletStatus,
    ) -> Result<u32, Box<dyn std::error::Error>> {
        seed_strategies(db, &profile.rules).await?;
        seed(db, &profile.rules).await?;
        assert!(paper_store::set_strategy_enabled(db, COPY_STRATEGY_ID, true, true, "test").await?);
        store::add_wallet(db, WALLET, WalletSource::Owner, "test").await?;
        store::set_status(db, WALLET, status, None, "test").await?;
        let copy = paper_store::list_strategies(db)
            .await?
            .into_iter()
            .find(|s| s.id == COPY_STRATEGY_ID)
            .unwrap();
        Ok(copy.active_version)
    }

    /// A leader swap of `mint` worth `sol` SOL at $100, detected now,
    /// `age_secs` after it happened.
    fn swap(
        mint: &str,
        side: Side,
        price: &str,
        sol: u64,
        held_after: u128,
        age_secs: i64,
    ) -> LeaderSwap {
        let now = OffsetDateTime::now_utc();
        LeaderSwap {
            wallet: WALLET.into(),
            probation: false,
            exits_only: false,
            signature: format!("{}{}", "5".repeat(80), uuid::Uuid::now_v7().simple())
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() && !"0OIl".contains(*c))
                .take(87)
                .collect(),
            mint: mint.into(),
            side,
            slot: 1,
            leader_at: now - Duration::seconds(age_secs),
            detected_at: now,
            decimals: 6,
            held_after,
            lamports: u128::from(sol) * 1_000_000_000,
            price_usd: d(price),
        }
    }

    /// Queue `swap` as due now and run.
    async fn handle(
        task: &mut PaperTask,
        db: &Database,
        market: &CopyMarket,
        swap: LeaderSwap,
    ) -> Result<(), Box<dyn std::error::Error>> {
        task.copy_receive(db, swap).await;
        for p in task.copy.pending.iter_mut() {
            p.due = Instant::now();
        }
        let mut fill = || Decimal::new(999_999, 6);
        task.copy_run(db, market, &mut fill).await?;
        Ok(())
    }

    async fn signals(db: &Database) -> Result<Vec<Signal>, Box<dyn std::error::Error>> {
        let since = OffsetDateTime::now_utc() - Duration::hours(1);
        Ok(store::list_signals(db, None, since, 100).await?)
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_followed_buy_fills_at_the_quote_and_exits_with_its_leader(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        let version = following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        // Our quote is 2% above the leader's price.
        market.quote(MINT_A, "0.00102");
        let mut task = PaperTask::new(profile.clone(), Arc::new(PaperHandle::new(true)));
        // The leader held 1,000 tokens and bought 1,000 more.
        let buy = swap(MINT_A, Side::Buy, "0.001", 1, 2_000_000_000, 3);
        handle(&mut task, &db, &market, buy).await?;

        let trips = paper_store::load_held_trips(&db).await?;
        assert_eq!(trips.len(), 1);
        let trip = &trips[0];
        assert_eq!(trip.strategy_version, version);
        // $25 at the quote (raw units, rounded down), less the entry
        // slippage.
        let quoted = raw_amount(d("25") / d("0.00102"), 6).unwrap();
        let (_, ours) = paper::buy_at_quote(
            d("25"),
            whole(u128::from(quoted), 6).unwrap(),
            copy_seed().entry_slippage_bps,
            &profile.costs,
            LANDS,
        )
        .unwrap();
        let rows = signals(&db).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].outcome,
            Outcome::Entered {
                trip_id: trip.id.clone()
            }
        );
        assert_eq!(rows[0].our_price_usd, Some(ours));
        assert_eq!(
            rows[0].lateness_bps,
            paper::lateness_bps(Side::Buy, ours, d("0.001"))
        );
        assert!(rows[0].lateness_bps.unwrap() > 200);

        // Selling 600 of the 2,000 held is 30% of the position, not 60% of
        // the buy: no exit. Down to 1,000 it is half: exit.
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_A, Side::Sell, "0.0011", 1, 1_400_000_000, 0),
        )
        .await?;
        assert_eq!(paper_store::load_held_trips(&db).await?.len(), 1);
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_A, Side::Sell, "0.0011", 1, 1_000_000_000, 0),
        )
        .await?;
        assert!(paper_store::load_held_trips(&db).await?.is_empty());
        let closed = paper_store::recent_closed_trips(&db, 1).await?;
        assert_eq!(closed[0].close.as_ref().unwrap().exit_reason, "leader_exit");
        let rows = signals(&db).await?;
        let exit = rows.iter().find(|s| s.side == Side::Sell).unwrap();
        assert_eq!(
            exit.outcome,
            Outcome::Entered {
                trip_id: trip.id.clone()
            }
        );
        assert_eq!(
            store::trip_wallets(&db, &[trip.id.as_str()]).await?.len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn stale_small_price_ran_and_sold_out_signals_are_skipped(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        let mut task = PaperTask::new(profile, Arc::new(PaperHandle::new(true)));
        // Seen 200 s after the leader's swap.
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 200),
        )
        .await?;
        // A 0.1 SOL buy.
        let mut small = swap(MINT_A, Side::Buy, "0.001", 0, 1_000, 1);
        small.lamports = 100_000_000;
        handle(&mut task, &db, &market, small).await?;
        // Our quote 20% above the leader's price.
        market.quote(MINT_A, "0.0012");
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 1),
        )
        .await?;
        market.quote(MINT_A, "0.001");
        // The leader sold out before our fill.
        let buy = swap(MINT_B, Side::Buy, "0.001", 1, 1_000, 1);
        task.copy_receive(&db, buy).await;
        let sale = swap(MINT_B, Side::Sell, "0.001", 1, 0, 0);
        task.copy_receive(&db, sale).await;
        // The sale is handled first, the buy when its fill time comes.
        task.copy_run(&db, &market, &mut || LANDS).await?;
        for p in task.copy.pending.iter_mut() {
            p.due = Instant::now();
        }
        task.copy_run(&db, &market, &mut || LANDS).await?;

        assert!(paper_store::load_held_trips(&db).await?.is_empty());
        let reasons: Vec<SkipReason> = signals(&db)
            .await?
            .into_iter()
            .filter_map(|s| match s.outcome {
                Outcome::Skipped(reason) => Some(reason),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasons,
            [
                SkipReason::Stale,
                SkipReason::SmallLeader,
                SkipReason::PriceRan,
                SkipReason::LeaderAlreadyOut
            ]
        );
        let ran = signals(&db).await?;
        let ran = ran
            .iter()
            .find(|s| s.outcome == Outcome::Skipped(SkipReason::PriceRan))
            .unwrap();
        assert!(ran.lateness_bps.unwrap() > 1_500);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn kill_switches_stop_entries_while_exits_continue(
    ) -> Result<(), Box<dyn std::error::Error>> {
        type Switch = fn(&PaperHandle);
        let switches: [(Switch, SkipReason); 3] = [
            (|h| h.pause_now(), SkipReason::Paused),
            (|h| h.disable_now(COPY_STRATEGY_ID), SkipReason::Disabled),
            (|h| h.copy.disable_now(WALLET), SkipReason::Disabled),
        ];
        for (switch, reason) in switches {
            let db = connect().await?;
            let profile = copy_profile(|_| ());
            following(&db, &profile, WalletStatus::Followed).await?;
            let market = CopyMarket::new();
            let paper = Arc::new(PaperHandle::new(true));
            let mut task = PaperTask::new(profile, paper.clone());
            handle(
                &mut task,
                &db,
                &market,
                swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 1),
            )
            .await?;
            assert_eq!(paper_store::load_held_trips(&db).await?.len(), 1);
            switch(&paper);
            // No new entry ...
            handle(
                &mut task,
                &db,
                &market,
                swap(MINT_B, Side::Buy, "0.001", 1, 1_000, 1),
            )
            .await?;
            let rows = signals(&db).await?;
            assert_eq!(rows.last().unwrap().outcome, Outcome::Skipped(reason));
            // ... but the leader's exit is still followed.
            handle(
                &mut task,
                &db,
                &market,
                swap(MINT_A, Side::Sell, "0.001", 1, 0, 0),
            )
            .await?;
            assert!(paper_store::load_held_trips(&db).await?.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_copy_entry_counts_toward_slots_and_risk() -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        // One position in all; each trade may lose at most 2.5% of $250.
        let profile = copy_profile(|json| {
            json["max_open_positions"] = 1.into();
            json["max_risk_per_trade_bps"] = 250.into();
        });
        following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        let mut task = PaperTask::new(profile.clone(), Arc::new(PaperHandle::new(true)));
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 1),
        )
        .await?;
        let held = paper_store::load_held_trips(&db).await?;
        assert_eq!(held.len(), 1);
        // Cut from $25 to what loses at most $6.25 at the stop.
        let at_stop = jarvis_onchain::config::loss_at_stop(
            Some(&copy_seed()),
            held[0].cost_usd,
            &profile.costs,
        )
        .unwrap();
        assert!(
            held[0].cost_usd < d("25") && at_stop <= d("6.25"),
            "{at_stop}"
        );
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_B, Side::Buy, "0.001", 1, 1_000, 1),
        )
        .await?;
        assert_eq!(
            signals(&db).await?.last().unwrap().outcome,
            Outcome::Skipped(SkipReason::Caps)
        );
        // The tick counts it too: no other strategy may enter.
        let book = load_book(&db).await;
        let strategies = paper_store::list_strategies(&db)
            .await
            .map_err(|_| "strategies");
        let versions = task.versions.clone();
        let lim = limits(
            &profile,
            &versions,
            &strategies,
            &book,
            &held,
            &BTreeMap::new(),
            OffsetDateTime::now_utc(),
        );
        assert_eq!(lim.open, 1);
        assert!(lim.open_risk_usd.is_some_and(|risk| risk >= at_stop));
        assert!(lim.enabled.iter().any(|e| e.0 == COPY_STRATEGY_ID));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn probation_signals_are_shadowed_and_open_no_trips(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        following(&db, &profile, WalletStatus::Probation).await?;
        // Shadows run while the copy strategy is disabled too.
        paper_store::set_strategy_enabled(&db, COPY_STRATEGY_ID, false, true, "test").await?;
        let market = CopyMarket::new();
        let mut task = PaperTask::new(profile, Arc::new(PaperHandle::new(true)));
        let mut buy = swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 1);
        buy.probation = true;
        handle(&mut task, &db, &market, buy).await?;
        market.quote(MINT_A, "0.0015");
        let mut sale = swap(MINT_A, Side::Sell, "0.0015", 1, 0, 0);
        sale.probation = true;
        handle(&mut task, &db, &market, sale).await?;
        assert!(paper_store::load_trips(&db).await?.is_empty());
        let rows = signals(&db).await?;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|s| s.outcome == Outcome::Shadow));
        assert!(rows.iter().all(|s| s.our_price_usd.is_some()));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_restart_exits_positions_whose_leader_holds_nothing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        // Room for two copy positions.
        let profile = copy_profile(|json| json["max_open_positions"] = 8.into());
        following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        let mut task = PaperTask::new(profile.clone(), Arc::new(PaperHandle::new(true)));
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 1),
        )
        .await?;
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_B, Side::Buy, "0.001", 1, 1_000, 1),
        )
        .await?;
        assert_eq!(paper_store::load_held_trips(&db).await?.len(), 2);

        // Restarted: the leader still holds MINT_B, not MINT_A.
        market.balances.lock().unwrap().insert(MINT_B.into(), 500);
        let paper = Arc::new(PaperHandle::new(true));
        let mut task = PaperTask::new(profile, paper.clone());
        let mut fill = || LANDS;
        task.copy_after_tick(&db, &market, &mut fill).await?;
        let held = paper_store::load_held_trips(&db).await?;
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].mint, MINT_B);
        let closed = paper_store::recent_closed_trips(&db, 1).await?;
        assert_eq!(closed[0].close.as_ref().unwrap().exit_reason, "leader_exit");
        assert_eq!(paper.copy.held_leaders(), [WALLET.to_owned()].into());
        // Its base is what the leader holds now: selling half of it exits.
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_B, Side::Sell, "0.001", 1, 250, 0),
        )
        .await?;
        assert!(paper_store::load_held_trips(&db).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn the_copy_strategy_is_seeded_disabled_and_only_with_its_section(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let config = |profile| StartConfig {
            profile,
            market: Box::new(CopyMarket::new()),
            resume_paused_at: None,
            brain: None,
            events: None,
        };
        // Without the section.
        let db = connect().await?;
        let plain = PaperProfile::parse(&fixture_json().to_string()).unwrap();
        start(db.clone(), Arc::new(PaperHandle::new(true)), config(plain)).await?;
        let strategies = paper_store::list_strategies(&db).await?;
        assert!(!strategies.iter().any(|s| s.id == COPY_STRATEGY_ID));
        assert_eq!(
            paper_store::list_strategy_versions(&db, COPY_STRATEGY_ID, 5)
                .await?
                .len(),
            0
        );

        // With it, on a fresh database: the legacy version records the
        // profile, which differs.
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        start(
            db.clone(),
            Arc::new(PaperHandle::new(true)),
            config(profile.clone()),
        )
        .await?;
        seed(&db, &profile.rules).await?;
        let strategies = paper_store::list_strategies(&db).await?;
        let copy = strategies
            .iter()
            .find(|s| s.id == COPY_STRATEGY_ID)
            .unwrap();
        assert!(!copy.enabled);
        assert!(copy.active_version > STRATEGY_VERSION_FLOOR + 3);
        let versions = paper_store::list_strategy_versions(&db, COPY_STRATEGY_ID, 5).await?;
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].family, paper_store::StrategyFamily::Copy);
        Ok(())
    }
    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_cut_short_run_loses_at_most_the_swap_in_hand(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        *market.hang.lock().unwrap() = true;
        let mut task = PaperTask::new(profile, Arc::new(PaperHandle::new(true)));
        for mint in [MINT_A, MINT_B, MINT_A] {
            task.copy_receive(&db, swap(mint, Side::Buy, "0.001", 1, 1_000, 1))
                .await;
        }
        for p in task.copy.pending.iter_mut() {
            p.due = Instant::now();
        }
        let mut fill = || LANDS;
        let run = task.copy_run(&db, &market, &mut fill);
        assert!(tokio::time::timeout(StdDuration::from_secs(3), run)
            .await
            .is_err());
        let seqs: Vec<u64> = task.copy.pending.iter().map(|p| p.seq).collect();
        assert_eq!(seqs, [2, 3]);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_buy_on_top_then_a_sale_back_to_the_start_exits(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        let mut task = PaperTask::new(profile, Arc::new(PaperHandle::new(true)));
        // We copy the leader's buy up to 100 tokens.
        let first = swap(MINT_A, Side::Buy, "0.001", 1, 100, 1);
        handle(&mut task, &db, &market, first).await?;
        assert_eq!(paper_store::load_held_trips(&db).await?.len(), 1);
        // It buys up to 1,000, then sells back down to 100: 90% of what it
        // held after its last buy. Received in that order, with no forced
        // fill times.
        let more = swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 0);
        task.copy_receive(&db, more).await;
        let sale = swap(MINT_A, Side::Sell, "0.001", 1, 100, 0);
        task.copy_receive(&db, sale).await;
        let mut fill = || LANDS;
        task.copy_run(&db, &market, &mut fill).await?;
        assert!(paper_store::load_held_trips(&db).await?.is_empty());
        let closed = paper_store::recent_closed_trips(&db, 1).await?;
        assert_eq!(closed[0].close.as_ref().unwrap().exit_reason, "leader_exit");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_restart_exits_when_the_leader_sold_while_core_was_down(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        let mut task = PaperTask::new(profile.clone(), Arc::new(PaperHandle::new(true)));
        // The leader held 1,000 after the buy we copied ...
        let buy = swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 1);
        market
            .entries
            .lock()
            .unwrap()
            .insert(buy.signature.clone(), 1_000);
        handle(&mut task, &db, &market, buy).await?;
        // ... and 400 now: it sold 60% while Core was down.
        market.balances.lock().unwrap().insert(MINT_A.into(), 400);
        let mut task = PaperTask::new(profile, Arc::new(PaperHandle::new(true)));
        let mut fill = || LANDS;
        task.copy_after_tick(&db, &market, &mut fill).await?;
        assert!(paper_store::load_held_trips(&db).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_sale_from_before_the_copied_buy_is_not_its_exit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        let mut task = PaperTask::new(profile, Arc::new(PaperHandle::new(true)));
        let mut buy = swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 1);
        buy.slot = 10;
        handle(&mut task, &db, &market, buy).await?;
        assert_eq!(paper_store::load_held_trips(&db).await?.len(), 1);
        // A sale of everything from an earlier slot, stamped after our fill
        // and seen after it: not this position's exit.
        let mut old = swap(MINT_A, Side::Sell, "0.001", 1, 0, 0);
        old.slot = 9;
        handle(&mut task, &db, &market, old).await?;
        assert_eq!(paper_store::load_held_trips(&db).await?.len(), 1);
        // The same sale in the buy's slot is.
        let mut sale = swap(MINT_A, Side::Sell, "0.001", 1, 0, 0);
        sale.slot = 10;
        handle(&mut task, &db, &market, sale).await?;
        assert!(paper_store::load_held_trips(&db).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_buy_on_top_the_leader_sold_out_of_exits_with_that_sale(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        let mut task = PaperTask::new(profile, Arc::new(PaperHandle::new(true)));
        handle(
            &mut task,
            &db,
            &market,
            swap(MINT_A, Side::Buy, "0.001", 1, 100, 1),
        )
        .await?;
        let trip = paper_store::load_held_trips(&db).await?.remove(0);
        // It buys up to 1,000, and sells back to 100 before that buy's turn:
        // no exit of the 100 we copied, but it sold out of the buy on top.
        task.copy_receive(&db, swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 0))
            .await;
        task.copy.pending[0].due = Instant::now() + StdDuration::from_secs(3_600);
        let sale = swap(MINT_A, Side::Sell, "0.001", 1, 100, 0);
        task.copy_receive(&db, sale.clone()).await;
        let mut fill = || LANDS;
        task.copy_run(&db, &market, &mut fill).await?;
        assert_eq!(task.copy.pending.len(), 1);
        assert_eq!(task.copy.pending[0].sold_by.as_ref(), Some(&sale));
        task.copy.pending[0].due = Instant::now();
        task.copy_run(&db, &market, &mut fill).await?;
        let leader = &task.copy.leaders[&trip.id];
        assert!(leader.exit_due);
        assert_eq!(leader.exit_swap.as_ref(), Some(&sale));
        assert_eq!(paper_store::load_held_trips(&db).await?.len(), 1);

        // The exit follows the next tick, with the sale as its signal.
        task.copy_after_tick(&db, &market, &mut fill).await?;
        assert!(paper_store::load_held_trips(&db).await?.is_empty());
        let closed = paper_store::recent_closed_trips(&db, 1).await?;
        assert_eq!(closed[0].close.as_ref().unwrap().exit_reason, "leader_exit");
        let rows = signals(&db).await?;
        let exit = rows.iter().find(|s| s.side == Side::Sell).unwrap();
        assert_eq!(exit.leader_signature, sale.signature);
        assert_eq!(exit.outcome, Outcome::Entered { trip_id: trip.id });
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_restart_reads_the_copied_buy_again_after_a_read_error(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let profile = copy_profile(|_| ());
        following(&db, &profile, WalletStatus::Followed).await?;
        let market = CopyMarket::new();
        let mut task = PaperTask::new(profile.clone(), Arc::new(PaperHandle::new(true)));
        let buy = swap(MINT_A, Side::Buy, "0.001", 1, 1_000, 1);
        market
            .entries
            .lock()
            .unwrap()
            .insert(buy.signature.clone(), 1_000);
        handle(&mut task, &db, &market, buy).await?;
        // Restarted after the leader sold 60%, and the copied buy cannot be
        // read yet: nothing is decided, the position stays.
        market.balances.lock().unwrap().insert(MINT_A.into(), 400);
        *market.swap_fails.lock().unwrap() = true;
        let mut task = PaperTask::new(profile, Arc::new(PaperHandle::new(true)));
        let mut fill = || LANDS;
        task.copy_after_tick(&db, &market, &mut fill).await?;
        assert_eq!(paper_store::load_held_trips(&db).await?.len(), 1);
        assert!(task.copy.leaders.is_empty() && task.copy.unmapped.is_empty());
        // Read after the next tick: the copy exits.
        *market.swap_fails.lock().unwrap() = false;
        task.copy_after_tick(&db, &market, &mut fill).await?;
        assert!(paper_store::load_held_trips(&db).await?.is_empty());
        Ok(())
    }
}
