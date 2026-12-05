//! The follower: polls the followed and probation wallets for new swaps and
//! queues them for the paper task. Reads only, on the primary RPC.
//!
//! Each wallet is polled on its own cadence: a leader of a held copy
//! position every 15 s, so its exit is seen soon; other wallets every
//! minute, and every 15 minutes once quiet for two weeks. One poll is one
//! `getSignaturesForAddress` since the last signature read plus at most
//! [`MAX_TX_PER_POLL`] transactions, oldest first, within [`POLL_TIMEOUT`].
//! All copy RPC calls share a daily budget: from 80% on, wallets without a
//! held position are polled every two minutes, and once it is spent only
//! the leaders of held positions are polled. A rate limit backs every poll
//! off. The cursor lives in memory: after a restart only swaps younger than
//! the loosest signal age are read again (the paper task reconciles held
//! positions from the leaders' balances).
//!
//! Within a slot, swaps keep the order `getSignaturesForAddress` lists them
//! in; that this is transaction order is not verified for every provider.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use jarvis_market_data::rpc::{SignatureInfo, MAX_SIGNATURES_PER_CALL};
use jarvis_market_data::swaps::{SwapEvent, WSOL_MINT};
use jarvis_market_data::MarketDataError;
use jarvis_onchain::config::copy_bounds;
use jarvis_onchain::copy::{self as onchain_copy, Activity, Side, WalletStatus};
use jarvis_onchain::profile::CopySettings;
use jarvis_store::Database;
use rust_decimal::Decimal;
use time::{Date, OffsetDateTime};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{record_queue_full, score, store, LeaderSwap, COPY_STRATEGY_ID, SIGNAL_QUEUE};
use crate::memecoin::{bounded, store as paper_store, MarketSource, PaperHandle, TxSwap};
use crate::realtime::Hub;

/// Signatures read per poll: one call reaches back to the cursor ...
pub const POLL_LIMIT: usize = MAX_SIGNATURES_PER_CALL;
/// ... and at most this many transactions are read, the oldest unread
/// first.
pub const MAX_TX_PER_POLL: usize = 10;
/// One poll of one wallet, every call included.
pub const POLL_TIMEOUT: StdDuration = StdDuration::from_secs(5);
/// A leader of a held copy position, never slowed down ...
pub const HELD_EVERY: StdDuration = StdDuration::from_secs(15);
/// ... other wallets ...
pub const WARM_EVERY: StdDuration = StdDuration::from_secs(60);
/// ... from 80% of the budget on ...
pub const THROTTLED_EVERY: StdDuration = StdDuration::from_secs(120);
/// ... and wallets quiet for two weeks.
pub const DORMANT_EVERY: StdDuration = StdDuration::from_secs(15 * 60);
/// Copy RPC calls per UTC day: polling, scoring and the harvest.
pub const DAILY_RPC_BUDGET: u32 = 12_000;
/// From this share of the budget on, wallets without a held position slow
/// down.
const THROTTLE_BPS: u64 = 8_000;
const STEP_EVERY: StdDuration = StdDuration::from_secs(5);
/// The wallets to poll and the copy strategy are read this often.
const REFRESH_EVERY: StdDuration = StdDuration::from_secs(60);
/// The SOL price that prices SOL-quoted swaps is read this often.
const SOL_PRICE_TTL: StdDuration = StdDuration::from_secs(60);
const SOL_PRICE_TIMEOUT: StdDuration = StdDuration::from_secs(5);
const LAMPORTS_PER_SOL: u64 = 1_000_000_000;
/// A rate limit backs off at least this long, doubling up to the max.
const BACKOFF_MIN: StdDuration = StdDuration::from_secs(30);
const BACKOFF_MAX: StdDuration = StdDuration::from_secs(15 * 60);
/// A transaction that cannot be read (the provider does not have it yet, or
/// its read fails or times out) holds the cursor this many polls, then is
/// passed. Rate limits do not count.
const MAX_TX_TRIES: u32 = 3;
/// Signatures remembered per wallet, so a swap is never queued twice.
const SEEN: usize = 64;

/// RPC calls counted per UTC day.
#[derive(Debug)]
pub struct Budget {
    day: Date,
    used: u32,
    limit: u32,
}

impl Budget {
    pub fn new(limit: u32, now: OffsetDateTime) -> Self {
        Self {
            day: utc_day(now),
            used: 0,
            limit,
        }
    }

    /// After a start the day's use so far is not known: count the share of
    /// the budget the day has used up in time.
    // ponytail: an estimate; persist the count if restarts during the day
    // become common (it needs a schema field).
    pub fn restarted(limit: u32, now: OffsetDateTime) -> Self {
        let now = now.to_offset(time::UtcOffset::UTC);
        let elapsed = u64::try_from((now - now.replace_time(time::Time::MIDNIGHT)).whole_seconds())
            .unwrap_or(0);
        let used = u64::from(limit) * elapsed.min(86_400) / 86_400;
        Self {
            used: u32::try_from(used).unwrap_or(limit),
            ..Self::new(limit, now)
        }
    }

    fn roll(&mut self, now: OffsetDateTime) {
        let today = utc_day(now);
        if today != self.day {
            self.day = today;
            self.used = 0;
        }
    }

    /// Count one call; `false` (nothing counted) when the day's budget is
    /// spent, unless the call is `exempt`.
    pub fn spend(&mut self, now: OffsetDateTime, exempt: bool) -> bool {
        self.spend_keeping(now, 0, exempt)
    }

    /// Count one call only while `reserve` calls stay unspent after it.
    pub fn spend_keeping(&mut self, now: OffsetDateTime, reserve: u32, exempt: bool) -> bool {
        self.roll(now);
        if self.used.saturating_add(reserve) >= self.limit && !exempt {
            return false;
        }
        self.used = self.used.saturating_add(1);
        true
    }

    /// At least [`THROTTLE_BPS`] of the day's budget is spent.
    pub fn throttled(&mut self, now: OffsetDateTime) -> bool {
        self.roll(now);
        u64::from(self.used) * 10_000 >= u64::from(self.limit) * THROTTLE_BPS
    }

    pub fn used(&self) -> u32 {
        self.used
    }

    pub fn limit(&self) -> u32 {
        self.limit
    }
}

fn utc_day(at: OffsetDateTime) -> Date {
    at.to_offset(time::UtcOffset::UTC).date()
}

/// Shared by the follower and the daily scoring.
pub type SharedBudget = Arc<Mutex<Budget>>;

/// Count one call against `budget`. A poisoned lock lets only exempt calls
/// through.
pub(super) fn spend(budget: &SharedBudget, now: OffsetDateTime, exempt: bool) -> bool {
    budget.lock().map_or(exempt, |mut b| b.spend(now, exempt))
}

/// How often a wallet is polled: a held position's leader always fast, a
/// wallet quiet for two weeks slowly, others slower once the budget is
/// throttled.
pub fn cadence(
    held: bool,
    last_swap_at: Option<OffsetDateTime>,
    throttled: bool,
    now: OffsetDateTime,
) -> StdDuration {
    let dormant =
        last_swap_at.is_some() && onchain_copy::activity(last_swap_at, now) != Activity::Active;
    match (held, dormant, throttled) {
        (true, _, _) => HELD_EVERY,
        (false, true, _) => DORMANT_EVERY,
        (false, false, true) => THROTTLED_EVERY,
        (false, false, false) => WARM_EVERY,
    }
}

/// Why a poll stopped.
#[derive(Debug, PartialEq, Eq)]
enum PollError {
    /// The day's budget is spent.
    Budget,
    /// Back off at least this long.
    RateLimited(StdDuration),
    Provider,
}

impl From<MarketDataError> for PollError {
    fn from(error: MarketDataError) -> Self {
        match error {
            MarketDataError::RateLimited {
                retry_after_secs, ..
            } => Self::RateLimited(StdDuration::from_secs(retry_after_secs)),
            MarketDataError::Status { status: 429, .. } => Self::RateLimited(StdDuration::ZERO),
            error => {
                tracing::warn!(%error, "memecoin copy: wallet poll failed");
                Self::Provider
            }
        }
    }
}

/// A wallet being polled.
#[derive(Debug, Default)]
struct Polled {
    probation: bool,
    /// Polled only for the exits of held positions.
    exits_only: bool,
    /// The newest signature read, and its block time.
    cursor: Option<(String, Option<i64>)>,
    /// Signatures read lately, never queued twice.
    seen: VecDeque<String>,
    /// A transaction that could not be read, and how often.
    failing: Option<(String, u32)>,
    last_poll: Option<Instant>,
    last_swap_at: Option<OffsetDateTime>,
}

impl Polled {
    fn saw(&mut self, signature: &str) {
        if self.seen.len() >= SEEN {
            self.seen.pop_front();
        }
        self.seen.push_back(signature.to_owned());
    }

    /// Move the cursor to `info`, never to an older block.
    fn advance(&mut self, info: &SignatureInfo) {
        let older = matches!(
            (&self.cursor, info.block_time),
            (Some((_, Some(at))), Some(time)) if time < *at
        );
        if !older {
            self.cursor = Some((info.signature.clone(), info.block_time));
        }
    }
}

/// One poll of `address` since its cursor, within [`POLL_TIMEOUT`]: the
/// swaps read, in slot order, and the error that stopped it, if any.
/// Transactions are read oldest first and the cursor moves only past those
/// read, so a poll cut short by its deadline, the budget, a failed read or
/// a transaction the provider does not have yet loses nothing. Without a
/// cursor (the first poll after a start) only the newest swaps younger than
/// the loosest signal age are read, and the cursor moves to the newest
/// signature only once all of them were read.
async fn poll(
    source: &dyn MarketSource,
    budget: &SharedBudget,
    address: &str,
    w: &mut Polled,
    exempt: bool,
    now: OffsetDateTime,
) -> (Vec<SwapEvent>, Option<PollError>) {
    let deadline = Instant::now() + POLL_TIMEOUT;
    if !spend(budget, now, exempt) {
        return (Vec::new(), Some(PollError::Budget));
    }
    let cursor = w.cursor.as_ref().map(|(signature, _)| signature.clone());
    let listed = source.signatures(address, None, cursor.as_deref(), POLL_LIMIT);
    let signatures = match tokio::time::timeout_at(deadline, listed).await {
        Ok(Ok(signatures)) => signatures,
        Ok(Err(error)) => return (Vec::new(), Some(error.into())),
        Err(_) => return (Vec::new(), Some(PollError::Provider)),
    };
    let max_age = i64::try_from(copy_bounds::MAX_SIGNAL_AGE_SECS.1).unwrap_or(i64::MAX);
    let fresh = |s: &&SignatureInfo| {
        s.block_time
            .is_some_and(|at| at >= now.unix_timestamp() - max_age)
    };
    // The list is newest first.
    // A lagging node may ignore `until`: nothing older than the cursor.
    let cursor_time = w.cursor.as_ref().and_then(|(_, at)| *at);
    let newer = |s: &&SignatureInfo| match (cursor_time, s.block_time) {
        (Some(cursor), Some(at)) => at >= cursor,
        _ => true,
    };
    let mut wanted: Vec<&SignatureInfo> = match cursor {
        Some(_) => signatures
            .iter()
            .rev()
            .filter(newer)
            .take(MAX_TX_PER_POLL)
            .collect(),
        None => signatures
            .iter()
            .filter(fresh)
            .take(MAX_TX_PER_POLL)
            .collect(),
    };
    if cursor.is_none() {
        wanted.reverse();
    }
    let mut events = Vec::new();
    let mut error = None;
    let mut all_read = true;
    for info in wanted {
        let known = w.seen.contains(&info.signature);
        if info.err.is_none() && !known {
            if !spend(budget, now, exempt) {
                all_read = false;
                break;
            }
            let swap = source.swap(&info.signature, Some(address));
            let failed = match tokio::time::timeout_at(deadline, swap).await {
                Ok(Ok(TxSwap::Swap(_, event))) => {
                    events.push(event);
                    None
                }
                Ok(Ok(TxSwap::NotSwap)) => None,
                Ok(Ok(TxSwap::Missing)) => Some(None),
                Ok(Err(e)) => match PollError::from(e) {
                    // A rate limit is the provider's, not this transaction's.
                    PollError::RateLimited(after) => {
                        error = Some(PollError::RateLimited(after));
                        all_read = false;
                        break;
                    }
                    other => Some(Some(other)),
                },
                Err(_) => Some(None),
            };
            if let Some(failure) = failed {
                // Missing, failing or slow: it holds the cursor a few polls,
                // then is passed, so one bad transaction cannot pin it.
                let tries = match &w.failing {
                    Some((signature, tries)) if *signature == info.signature => tries + 1,
                    _ => 1,
                };
                if tries < MAX_TX_TRIES {
                    w.failing = Some((info.signature.clone(), tries));
                    error = failure;
                    all_read = false;
                    break;
                }
                tracing::warn!("memecoin copy: a transaction that could not be read was passed");
                w.failing = None;
            }
        }
        if !known {
            w.saw(&info.signature);
        }
        if cursor.is_some() {
            w.advance(info);
        }
    }
    if cursor.is_none() && all_read {
        if let Some(newest) = signatures.first() {
            w.advance(newest);
        }
    }
    events.sort_by_key(|event| event.slot);
    (events, error)
}

/// Queue `swaps`; those a full queue refuses come back.
pub(super) fn deliver(tx: &mpsc::Sender<LeaderSwap>, swaps: Vec<LeaderSwap>) -> Vec<LeaderSwap> {
    let mut dropped = Vec::new();
    for swap in swaps {
        match tx.try_send(swap) {
            Ok(()) => {}
            Err(TrySendError::Full(swap)) => dropped.push(swap),
            Err(TrySendError::Closed(_)) => break,
        }
    }
    dropped
}

pub struct Follower {
    db: Database,
    source: Arc<dyn MarketSource>,
    handle: Arc<PaperHandle>,
    settings: CopySettings,
    max_position_usd: Decimal,
    tx: mpsc::Sender<LeaderSwap>,
    budget: SharedBudget,
    polled: BTreeMap<String, Polled>,
    backoff: Option<(Instant, StdDuration)>,
    /// The last SOL price read, and when.
    sol_usd: Option<(Decimal, Instant)>,
    refreshed_at: Option<Instant>,
    /// The copy strategy's active version and enabled flag, as last read.
    strategy: Option<(u32, bool)>,
    scoring: Option<JoinHandle<()>>,
    history: score::HistoryCache,
    /// Sales of held positions' leaders a full queue refused, sent first
    /// next time.
    sales_waiting: Vec<LeaderSwap>,
    /// The UTC day of the last scoring run, or of the last scores read.
    scored_on: Option<Date>,
    events: Option<Hub>,
}

/// The daily scoring stops with the follower.
impl Drop for Follower {
    fn drop(&mut self) {
        if let Some(run) = self.scoring.take() {
            run.abort();
        }
    }
}

impl Follower {
    pub fn new(
        db: Database,
        source: Arc<dyn MarketSource>,
        handle: Arc<PaperHandle>,
        settings: CopySettings,
        max_position_usd: Decimal,
        tx: mpsc::Sender<LeaderSwap>,
        events: Option<Hub>,
    ) -> Self {
        let now = OffsetDateTime::now_utc();
        let budget = handle.copy.configure(settings.gates, max_position_usd, now);
        Self {
            db,
            source,
            handle,
            settings,
            max_position_usd,
            tx,
            budget,
            polled: BTreeMap::new(),
            backoff: None,
            sol_usd: None,
            refreshed_at: None,
            strategy: None,
            scoring: None,
            history: score::HistoryCache::default(),
            sales_waiting: Vec::new(),
            scored_on: None,
            events,
        }
    }

    /// Poll until the paper task is gone.
    pub async fn run(mut self) {
        let mut interval = tokio::time::interval(STEP_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if self.tx.is_closed() {
                return;
            }
            let now = OffsetDateTime::now_utc();
            if self
                .refreshed_at
                .is_none_or(|at| at.elapsed() >= REFRESH_EVERY)
            {
                self.refresh(now).await;
            }
            self.score_when_due(now);
            let mut swaps = std::mem::take(&mut self.sales_waiting);
            swaps.extend(self.poll_due(now).await);
            self.queue(swaps).await;
        }
    }

    /// Queue `swaps`. What a full queue refuses: a sale of a held
    /// position's leader is kept for the next step, as it may be its exit;
    /// anything else is dropped and recorded as `queue_full`.
    async fn queue(&mut self, swaps: Vec<LeaderSwap>) {
        let held = self.handle.copy.held_leaders();
        for swap in deliver(&self.tx, swaps) {
            let keep = swap.side == Side::Sell
                && held.contains(&swap.wallet)
                && self.sales_waiting.len() < SIGNAL_QUEUE;
            if keep {
                self.sales_waiting.push(swap);
                continue;
            }
            tracing::warn!("memecoin copy: paper queue full; swap dropped");
            if let Some((version, _)) = self.strategy {
                record_queue_full(&self.db, &swap, version).await;
            }
        }
    }

    /// Read the wallets to poll: the followed and probation wallets the
    /// owner has not disabled, followed first and best scored first, at
    /// most the profile's `max_polled_wallets`, and on top of those the
    /// leaders of held copy positions whatever their state, so their exits
    /// follow. Cursors are kept.
    async fn refresh(&mut self, now: OffsetDateTime) {
        self.refreshed_at = Some(Instant::now());
        // Owner enables written before this read are seen by it.
        let reprobation = self.handle.copy.reprobation_pending();
        let Ok(wallets) = bounded("copy wallets", store::list_wallets(&self.db)).await else {
            return;
        };
        let Ok(strategies) = bounded("strategies", paper_store::list_strategies(&self.db)).await
        else {
            return;
        };
        self.strategy = strategies
            .iter()
            .find(|s| s.id == COPY_STRATEGY_ID)
            .map(|s| (s.active_version, s.enabled));
        if wallets
            .iter()
            .filter_map(|w| w.stats.scored_at)
            .any(|at| utc_day(at) == utc_day(now))
        {
            self.scored_on = Some(utc_day(now));
        }
        let mut chosen: Vec<&store::Wallet> = wallets
            .iter()
            .filter(|w| {
                matches!(w.status, WalletStatus::Followed | WalletStatus::Probation)
                    && !w.disabled_by_owner
            })
            .collect();
        chosen.sort_by(|a, b| {
            (b.status == WalletStatus::Followed)
                .cmp(&(a.status == WalletStatus::Followed))
                .then(b.stats.score.cmp(&a.stats.score))
                .then(a.address.cmp(&b.address))
        });
        chosen.truncate(self.settings.max_polled_wallets);
        let mut next: BTreeMap<String, (bool, bool, Option<OffsetDateTime>)> = chosen
            .iter()
            .map(|w| {
                let probation = w.status == WalletStatus::Probation;
                (w.address.clone(), (probation, false, w.stats.last_trade_at))
            })
            .collect();
        for leader in self.handle.copy.held_leaders() {
            let last = wallets
                .iter()
                .find(|w| w.address == leader)
                .and_then(|w| w.stats.last_trade_at);
            next.entry(leader).or_insert((false, true, last));
        }
        let mut polled = BTreeMap::new();
        for (address, (probation, exits_only, last_trade_at)) in next {
            let mut entry = self.polled.remove(&address).unwrap_or_default();
            entry.probation = probation;
            entry.exits_only = exits_only;
            entry.last_swap_at = entry.last_swap_at.max(last_trade_at);
            polled.insert(address, entry);
        }
        self.polled = polled;
        self.handle.copy.reprobation_read(&reprobation);
    }

    /// Start the daily scoring when no wallet was scored today. One run a
    /// UTC day: a run that fails is not retried before the next day, so a
    /// failing provider cannot spend the budget on harvests.
    // ponytail: "started today" lives in memory (and in the scores once
    // written), so a crash loop before any score is written reruns the
    // harvest; persist a marker if that happens (0026 has no field for it).
    fn score_when_due(&mut self, now: OffsetDateTime) {
        let running = self.scoring.as_ref().is_some_and(|run| !run.is_finished());
        if running || self.scored_on == Some(utc_day(now)) {
            return;
        }
        self.scored_on = Some(utc_day(now));
        let env = score::ScoreEnv {
            db: self.db.clone(),
            source: self.source.clone(),
            budget: self.budget.clone(),
            settings: self.settings.clone(),
            max_position_usd: self.max_position_usd,
            history: self.history.clone(),
            pace: score::PACE,
            events: self.events.clone(),
        };
        self.scoring = Some(tokio::spawn(score::daily(env)));
    }

    /// A fresh SOL price, read at most every [`SOL_PRICE_TTL`]; `None` when
    /// it cannot be read (the last one read is kept).
    async fn fresh_sol_usd(&mut self) -> Option<Decimal> {
        if let Some((price, at)) = self.sol_usd {
            if at.elapsed() < SOL_PRICE_TTL {
                return Some(price);
            }
        }
        let quote = self.source.sell_quote(WSOL_MINT, LAMPORTS_PER_SOL);
        match tokio::time::timeout(SOL_PRICE_TIMEOUT, quote).await {
            Ok(Ok(Some(price))) if price > Decimal::ZERO => {
                self.sol_usd = Some((price, Instant::now()));
                Some(price)
            }
            _ => None,
        }
    }

    /// Poll every wallet that is due. While paused only the leaders of held
    /// positions are; while the copy strategy cannot enter, those and the
    /// wallets on probation. Without a fresh SOL price only the leaders of
    /// held positions are, priced at the last price read, if any.
    async fn poll_due(&mut self, now: OffsetDateTime) -> Vec<LeaderSwap> {
        if self
            .backoff
            .is_some_and(|(until, _)| Instant::now() < until)
        {
            return Vec::new();
        }
        let held = self.handle.copy.held_leaders();
        let paused = self.handle.paused();
        let entries = self.strategy.is_some_and(|(_, enabled)| enabled)
            && !self.handle.disabled(COPY_STRATEGY_ID);
        let throttled = self.budget.lock().map_or(true, |mut b| b.throttled(now));
        let mut due: Vec<String> = self
            .polled
            .iter()
            .filter(|(address, w)| {
                let holds = held.contains(*address);
                let wanted = holds
                    || (!paused
                        && !w.exits_only
                        && !self.handle.copy.disabled(address)
                        && (w.probation || entries));
                let every = cadence(holds, w.last_swap_at, throttled, now);
                wanted && w.last_poll.is_none_or(|at| at.elapsed() >= every)
            })
            .map(|(address, _)| address.clone())
            .collect();
        if due.is_empty() {
            return Vec::new();
        }
        let sol_usd = match self.fresh_sol_usd().await {
            Some(price) => Some(price),
            None => {
                tracing::warn!("memecoin copy: no SOL price; only held positions' leaders polled");
                due.retain(|address| held.contains(address));
                self.sol_usd.map(|(price, _)| price)
            }
        };
        self.poll_wallets(&due, &held, sol_usd, now).await
    }

    async fn poll_wallets(
        &mut self,
        due: &[String],
        held: &HashSet<String>,
        sol_usd: Option<Decimal>,
        now: OffsetDateTime,
    ) -> Vec<LeaderSwap> {
        let mut out = Vec::new();
        for address in due {
            let Some(w) = self.polled.get_mut(address) else {
                continue;
            };
            let exempt = held.contains(address);
            let (events, error) =
                poll(self.source.as_ref(), &self.budget, address, w, exempt, now).await;
            w.last_poll = Some(Instant::now());
            let detected_at = OffsetDateTime::now_utc();
            let probation = w.probation || self.handle.copy.on_reprobation(address);
            for event in &events {
                if let Some(mut swap) =
                    LeaderSwap::new(address, probation, event, sol_usd, detected_at)
                {
                    swap.exits_only = w.exits_only;
                    w.last_swap_at = w.last_swap_at.max(Some(swap.leader_at));
                    out.push(swap);
                }
            }
            match error {
                None => self.backoff = None,
                Some(PollError::RateLimited(after)) => {
                    let step = self
                        .backoff
                        .map_or(BACKOFF_MIN, |(_, step)| (step * 2).min(BACKOFF_MAX))
                        .max(after.min(BACKOFF_MAX));
                    tracing::warn!(
                        secs = step.as_secs(),
                        "memecoin copy: rate limited; polling backs off"
                    );
                    self.backoff = Some((Instant::now() + step, step));
                    break;
                }
                Some(PollError::Budget | PollError::Provider) => {}
            }
        }
        out
    }
}
#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use jarvis_market_data::dexscreener::Pair;
    use jarvis_market_data::swaps::{self as swaps, Quote};
    use jarvis_onchain::copy::GateRules;
    use jarvis_onchain::types::TokenSnapshot;

    use super::*;

    const WALLET: &str = "6pKzXHu1bVW9QY2HzVYtBVAp8fyhv7AjSoq2N3gX2LpQ";
    const HELD: &str = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
    const MINT: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";

    /// A distinct base58 signature per `n`.
    fn sig(n: usize) -> String {
        format!("{}{n:08}", "A".repeat(80)).replace('0', "z")
    }

    /// A wallet's transactions newest first: signature, slot and side.
    type Script = Vec<(String, u64, swaps::Side)>;

    /// `n` buys in slots `from..from + n`, newest first.
    fn buys(from: usize, n: usize) -> Script {
        (from..from + n)
            .rev()
            .map(|i| (sig(i + 1), i as u64, swaps::Side::Buy))
            .collect()
    }

    /// Answers polls from a script and counts every call.
    #[derive(Default)]
    struct Wallets {
        txs: Mutex<BTreeMap<String, Script>>,
        calls: Mutex<Vec<String>>,
        rate_limited: Mutex<bool>,
        /// Rate limited from this many transaction reads on.
        tx_limit: Mutex<Option<usize>>,
        /// Signatures the provider does not have yet.
        missing: Mutex<HashSet<String>>,
        /// Signatures whose read always fails.
        broken: Mutex<HashSet<String>>,
        no_price: Mutex<bool>,
        block_time: i64,
    }

    impl Wallets {
        fn at(block_time: i64) -> Arc<Self> {
            Arc::new(Self {
                block_time,
                ..Self::default()
            })
        }

        fn script(&self, wallet: &str, script: Script) {
            self.txs.lock().unwrap().insert(wallet.into(), script);
        }

        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn rate_limit() -> MarketDataError {
            MarketDataError::RateLimited {
                provider: jarvis_market_data::Provider::SolanaRpc(0),
                retry_after_secs: 60,
            }
        }
    }

    #[async_trait]
    impl MarketSource for Wallets {
        async fn pairs(&self, _: &[&str]) -> Result<Vec<Pair>, MarketDataError> {
            Ok(Vec::new())
        }

        async fn entry_snapshot(
            &self,
            _: &Pair,
            _: Decimal,
            _: OffsetDateTime,
        ) -> Result<TokenSnapshot, MarketDataError> {
            Err(MarketDataError::NotFound("snapshot"))
        }

        async fn sell_quote(&self, _: &str, _: u64) -> Result<Option<Decimal>, MarketDataError> {
            if *self.no_price.lock().unwrap() {
                return Err(MarketDataError::NotFound("price"));
            }
            Ok(Some(Decimal::from(150)))
        }

        async fn signatures(
            &self,
            address: &str,
            _before: Option<&str>,
            until: Option<&str>,
            limit: usize,
        ) -> Result<Vec<SignatureInfo>, MarketDataError> {
            self.calls.lock().unwrap().push(format!("sigs {address}"));
            if *self.rate_limited.lock().unwrap() {
                return Err(Self::rate_limit());
            }
            let txs = self.txs.lock().unwrap();
            Ok(txs
                .get(address)
                .into_iter()
                .flatten()
                .take_while(|(s, _, _)| Some(s.as_str()) != until)
                .take(limit)
                .map(|(signature, _, _)| SignatureInfo {
                    signature: signature.clone(),
                    block_time: Some(self.block_time),
                    err: None,
                })
                .collect())
        }

        async fn swap(
            &self,
            signature: &str,
            wallet: Option<&str>,
        ) -> Result<TxSwap, MarketDataError> {
            let reads = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(format!("tx {signature}"));
                calls.iter().filter(|c| c.starts_with("tx ")).count()
            };
            if self
                .tx_limit
                .lock()
                .unwrap()
                .is_some_and(|limit| reads > limit)
            {
                return Err(Self::rate_limit());
            }
            if self.broken.lock().unwrap().contains(signature) {
                return Err(MarketDataError::NotFound("transaction"));
            }
            if self.missing.lock().unwrap().contains(signature) {
                return Ok(TxSwap::Missing);
            }
            let wallet = wallet.unwrap().to_owned();
            let txs = self.txs.lock().unwrap();
            let Some((_, slot, side)) = txs[&wallet].iter().find(|(s, _, _)| s == signature) else {
                return Ok(TxSwap::NotSwap);
            };
            let event = SwapEvent {
                signature: signature.to_owned(),
                slot: *slot,
                block_time: Some(self.block_time),
                mint: MINT.into(),
                side: *side,
                token_amount: 1_000_000,
                token_decimals: 6,
                quote: Quote::Sol,
                quote_amount: 500_000_000,
                token_after: 1_000_000,
                fee_lamports: 5_000,
            };
            Ok(TxSwap::Swap(wallet, event))
        }
    }

    fn follower(source: Arc<Wallets>, capacity: usize) -> (Follower, mpsc::Receiver<LeaderSwap>) {
        let (tx, rx) = mpsc::channel(capacity);
        let settings = CopySettings {
            wallets: Vec::new(),
            max_polled_wallets: 5,
            gates: GateRules::default(),
        };
        let mut f = Follower::new(
            Database::init(),
            source,
            Arc::new(PaperHandle::new(true)),
            settings,
            Decimal::from(25),
            tx,
            None,
        );
        f.budget = Arc::new(Mutex::new(Budget::new(
            DAILY_RPC_BUDGET,
            OffsetDateTime::now_utc(),
        )));
        f.strategy = Some((1_000_004, true));
        (f, rx)
    }

    fn watch(f: &mut Follower, address: &str, probation: bool) {
        f.polled.insert(
            address.to_owned(),
            Polled {
                probation,
                ..Polled::default()
            },
        );
    }

    /// Make `address` due and poll.
    async fn poll_now(f: &mut Follower, address: &str) -> Vec<LeaderSwap> {
        f.polled.get_mut(address).unwrap().last_poll = None;
        f.poll_due(OffsetDateTime::now_utc()).await
    }

    fn slots(swaps: &[LeaderSwap]) -> Vec<u64> {
        swaps.iter().map(|s| s.slot).collect()
    }

    #[test]
    fn cadence_is_fast_for_held_leaders_only() {
        let now = OffsetDateTime::now_utc();
        let recent = Some(now - time::Duration::minutes(5));
        let quiet = Some(now - time::Duration::days(15));
        assert_eq!(cadence(true, recent, false, now), HELD_EVERY);
        assert_eq!(cadence(true, quiet, true, now), HELD_EVERY);
        assert_eq!(cadence(false, recent, false, now), WARM_EVERY);
        assert_eq!(cadence(false, None, false, now), WARM_EVERY);
        assert_eq!(cadence(false, recent, true, now), THROTTLED_EVERY);
        assert_eq!(cadence(false, quiet, false, now), DORMANT_EVERY);
    }

    #[test]
    fn the_budget_throttles_keeps_reserves_and_resets_daily() {
        let now = OffsetDateTime::now_utc();
        let mut budget = Budget::new(10, now);
        for _ in 0..7 {
            assert!(budget.spend(now, false));
        }
        assert!(!budget.throttled(now));
        // Scoring keeps a reserve for polling.
        assert!(!budget.spend_keeping(now, 3, false));
        assert!(budget.spend_keeping(now, 2, false));
        assert!(budget.throttled(now));
        assert!(budget.spend(now, false) && budget.spend(now, false));
        assert!(!budget.spend(now, false), "spent");
        assert!(budget.spend(now, true), "held leaders still poll");
        assert_eq!(budget.used(), 11);
        let tomorrow = now + time::Duration::days(1);
        assert!(!budget.throttled(tomorrow));
        assert!(budget.spend(tomorrow, false));
        // After a start, the part of the day gone counts as spent.
        let noon = now.replace_time(time::Time::from_hms(12, 0, 0).unwrap());
        assert_eq!(Budget::restarted(12_000, noon).used(), 6_000);
        // A poisoned lock lets only exempt calls through.
        let shared: SharedBudget = Arc::new(Mutex::new(Budget::new(10, now)));
        let poisoned = shared.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert!(!spend(&shared, now, false));
        assert!(spend(&shared, now, true));
    }

    #[tokio::test]
    async fn a_throttled_budget_slows_other_wallets_never_held_leaders() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        source.script(WALLET, buys(1, 1));
        source.script(HELD, buys(100, 1));
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        watch(&mut f, HELD, false);
        f.handle.copy.set_held_leaders([HELD.to_owned()].into());
        let now = OffsetDateTime::now_utc();
        assert_eq!(f.poll_due(now).await.len(), 2);
        f.budget.lock().unwrap().used = DAILY_RPC_BUDGET * 8 / 10;
        let ago = |d: StdDuration| Some(Instant::now() - d);
        f.polled.get_mut(WALLET).unwrap().last_poll = ago(WARM_EVERY);
        f.polled.get_mut(HELD).unwrap().last_poll = ago(HELD_EVERY);
        let calls = source.calls.lock().unwrap().clone();
        f.poll_due(now).await;
        let new: Vec<String> = source.calls.lock().unwrap()[calls.len()..].to_vec();
        assert_eq!(new, [format!("sigs {HELD}")], "only the held leader");
        f.polled.get_mut(WALLET).unwrap().last_poll = ago(THROTTLED_EVERY);
        let calls = source.calls();
        f.poll_due(now).await;
        assert!(source.calls() > calls);
        // Spent: only the held leader is polled.
        f.budget.lock().unwrap().used = DAILY_RPC_BUDGET;
        source.script(HELD, buys(100, 2));
        f.polled.get_mut(HELD).unwrap().exits_only = true;
        f.polled.get_mut(WALLET).unwrap().last_poll = None;
        f.polled.get_mut(HELD).unwrap().last_poll = None;
        let swaps = f.poll_due(now).await;
        assert_eq!(swaps.len(), 1);
        assert_eq!(swaps[0].wallet, HELD);
        assert!(swaps[0].exits_only);
    }

    #[tokio::test]
    async fn polls_read_new_swaps_in_order_and_stop_on_kill_switches() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        // Newest first: two swaps in slot 12 and one in slot 11.
        source.script(
            WALLET,
            vec![
                (sig(3), 12, swaps::Side::Sell),
                (sig(2), 12, swaps::Side::Buy),
                (sig(1), 11, swaps::Side::Buy),
            ],
        );
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, true);
        let swaps = poll_now(&mut f, WALLET).await;
        let order: Vec<(u64, Side)> = swaps.iter().map(|s| (s.slot, s.side)).collect();
        assert_eq!(order, [(11, Side::Buy), (12, Side::Buy), (12, Side::Sell)]);
        assert!(swaps.iter().all(|s| s.probation));
        // 0.5 SOL at $150 for one token.
        assert_eq!(swaps[0].price_usd, Decimal::from(75));
        assert_eq!(swaps[0].lamports, 500_000_000);
        assert!(poll_now(&mut f, WALLET).await.is_empty(), "cursor moved");

        f.handle.pause_now();
        let calls = source.calls();
        assert!(poll_now(&mut f, WALLET).await.is_empty());
        assert_eq!(source.calls(), calls, "paused: not polled");
    }

    #[tokio::test]
    async fn a_wallet_enabled_again_is_shadowed_until_the_follower_reads_it() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        source.script(WALLET, vec![(sig(1), 11, swaps::Side::Buy)]);
        let (mut f, _rx) = follower(source.clone(), 8);
        // Followed when last read; the owner then disabled and enabled it.
        watch(&mut f, WALLET, false);
        f.handle.copy.reprobation(WALLET);
        let swaps = poll_now(&mut f, WALLET).await;
        assert_eq!(swaps.len(), 1);
        assert!(swaps[0].probation);
        // A read that fails changes nothing.
        f.refresh(OffsetDateTime::now_utc()).await;
        assert!(f.handle.copy.on_reprobation(WALLET));
        // Only enables written before a read are cleared by it.
        let copy = &f.handle.copy;
        let before = copy.reprobation_pending();
        copy.reprobation(HELD);
        copy.reprobation_read(&before);
        assert!(!copy.on_reprobation(WALLET));
        assert!(copy.on_reprobation(HELD));
    }

    #[tokio::test]
    async fn a_disabled_wallet_or_strategy_is_not_polled_for_entries() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        f.handle.copy.disable_now(WALLET);
        poll_now(&mut f, WALLET).await;
        assert_eq!(source.calls(), 0);
        f.handle.copy.clear_disabled(WALLET);
        f.handle.disable_now(COPY_STRATEGY_ID);
        poll_now(&mut f, WALLET).await;
        assert_eq!(source.calls(), 0);
        // A probation wallet is still shadowed.
        f.polled.get_mut(WALLET).unwrap().probation = true;
        poll_now(&mut f, WALLET).await;
        assert_eq!(source.calls(), 1);
    }

    #[tokio::test]
    async fn the_first_poll_skips_old_swaps_and_a_rate_limit_backs_off() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp() - 600);
        source.script(WALLET, buys(1, 1));
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        // Ten minutes old after a restart: not read, but the cursor is set.
        assert!(poll_now(&mut f, WALLET).await.is_empty());
        assert_eq!(*source.calls.lock().unwrap(), [format!("sigs {WALLET}")]);
        assert_eq!(f.polled[WALLET].cursor.as_ref().unwrap().0, sig(2));

        *source.rate_limited.lock().unwrap() = true;
        poll_now(&mut f, WALLET).await;
        let (until, step) = f.backoff.unwrap();
        assert_eq!(step, StdDuration::from_secs(60));
        assert!(until > Instant::now());
        let calls = source.calls();
        poll_now(&mut f, WALLET).await;
        assert_eq!(source.calls(), calls, "backing off");
    }

    #[tokio::test]
    async fn many_new_signatures_are_read_ten_at_a_time_and_none_is_skipped() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        source.script(WALLET, buys(0, 15));
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        // After a start: the newest ten.
        assert_eq!(
            slots(&poll_now(&mut f, WALLET).await),
            (5..15).collect::<Vec<_>>()
        );
        // Then 45 new ones, more than one old-style page of 20: the oldest
        // unread ten each poll, one signature call each.
        let mut script = buys(15, 45);
        script.extend(buys(0, 15));
        source.script(WALLET, script);
        let mut read = Vec::new();
        for _ in 0..6 {
            read.extend(slots(&poll_now(&mut f, WALLET).await));
        }
        assert_eq!(read, (15..60).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_transaction_the_provider_lacks_holds_the_cursor_then_is_passed() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        source.script(WALLET, buys(0, 1));
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        poll_now(&mut f, WALLET).await;
        let mut script = buys(1, 3);
        script.extend(buys(0, 1));
        source.script(WALLET, script);
        // Slot 2 is not there yet: slot 1 is read, the cursor waits.
        source.missing.lock().unwrap().insert(sig(3));
        assert_eq!(slots(&poll_now(&mut f, WALLET).await), [1]);
        assert!(poll_now(&mut f, WALLET).await.is_empty());
        // It arrives: read, and slot 3 after it.
        source.missing.lock().unwrap().clear();
        assert_eq!(slots(&poll_now(&mut f, WALLET).await), [2, 3]);
        // One that never arrives is passed after three tries.
        let mut script = buys(4, 2);
        script.extend(buys(1, 3));
        script.extend(buys(0, 1));
        source.script(WALLET, script);
        source.missing.lock().unwrap().insert(sig(5));
        assert!(poll_now(&mut f, WALLET).await.is_empty());
        assert!(poll_now(&mut f, WALLET).await.is_empty());
        assert_eq!(slots(&poll_now(&mut f, WALLET).await), [5]);
    }

    #[tokio::test]
    async fn a_transaction_whose_read_always_fails_is_passed() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        source.script(WALLET, buys(0, 1));
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        poll_now(&mut f, WALLET).await;
        let mut script = buys(1, 2);
        script.extend(buys(0, 1));
        source.script(WALLET, script);
        source.broken.lock().unwrap().insert(sig(2));
        assert!(poll_now(&mut f, WALLET).await.is_empty());
        assert!(poll_now(&mut f, WALLET).await.is_empty());
        assert_eq!(slots(&poll_now(&mut f, WALLET).await), [2]);
        assert!(f.backoff.is_none(), "not a rate limit");
    }

    #[tokio::test]
    async fn nothing_older_than_the_cursor_is_read() {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let source = Wallets::at(now);
        source.script(WALLET, buys(0, 1));
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        poll_now(&mut f, WALLET).await;
        // A lagging node lists older transactions as new.
        f.polled.get_mut(WALLET).unwrap().cursor = Some((sig(99), Some(now + 60)));
        let mut script = buys(1, 2);
        script.extend(buys(0, 1));
        source.script(WALLET, script);
        assert!(poll_now(&mut f, WALLET).await.is_empty());
        assert_eq!(f.polled[WALLET].cursor.as_ref().unwrap().0, sig(99));
    }

    #[tokio::test]
    async fn a_rate_limit_mid_poll_keeps_what_was_read_and_backs_off() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        source.script(WALLET, buys(0, 1));
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        poll_now(&mut f, WALLET).await;
        let mut script = buys(1, 5);
        script.extend(buys(0, 1));
        source.script(WALLET, script);
        // Two more transaction reads, then a rate limit.
        *source.tx_limit.lock().unwrap() = Some(3);
        assert_eq!(slots(&poll_now(&mut f, WALLET).await), [1, 2]);
        assert!(f.backoff.is_some());
        f.backoff = None;
        *source.tx_limit.lock().unwrap() = None;
        assert_eq!(slots(&poll_now(&mut f, WALLET).await), [3, 4, 5]);
    }

    #[tokio::test]
    async fn a_restart_poll_cut_short_reads_nothing_twice() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        source.script(WALLET, buys(0, 4));
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        *source.tx_limit.lock().unwrap() = Some(2);
        assert_eq!(slots(&poll_now(&mut f, WALLET).await), [0, 1]);
        assert!(f.polled[WALLET].cursor.is_none(), "not all read");
        f.backoff = None;
        *source.tx_limit.lock().unwrap() = None;
        assert_eq!(slots(&poll_now(&mut f, WALLET).await), [2, 3]);
        assert_eq!(f.polled[WALLET].cursor.as_ref().unwrap().0, sig(4));
    }

    #[tokio::test]
    async fn without_a_sol_price_only_held_leaders_are_polled() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        source.script(WALLET, buys(1, 1));
        source.script(HELD, buys(100, 1));
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        watch(&mut f, HELD, false);
        f.handle.copy.set_held_leaders([HELD.to_owned()].into());
        *source.no_price.lock().unwrap() = true;
        let swaps = f.poll_due(OffsetDateTime::now_utc()).await;
        assert_eq!(swaps.len(), 1);
        assert_eq!(
            (swaps[0].wallet.as_str(), swaps[0].price_usd),
            (HELD, Decimal::ZERO)
        );
        // With a price read before, that one is used.
        f.sol_usd = Some((Decimal::from(100), Instant::now() - SOL_PRICE_TTL));
        source.script(HELD, buys(100, 2));
        let swaps = poll_now(&mut f, HELD).await;
        assert_eq!(swaps[0].price_usd, Decimal::from(50));
    }

    #[tokio::test]
    async fn a_full_queue_keeps_held_leaders_sales_only() {
        let source = Wallets::at(OffsetDateTime::now_utc().unix_timestamp());
        let (mut f, mut rx) = follower(source, 1);
        f.strategy = None;
        f.handle.copy.set_held_leaders([HELD.to_owned()].into());
        let event = SwapEvent {
            signature: sig(1),
            slot: 1,
            block_time: Some(OffsetDateTime::now_utc().unix_timestamp()),
            mint: MINT.into(),
            side: swaps::Side::Sell,
            token_amount: 1_000_000,
            token_decimals: 6,
            quote: Quote::Usdc,
            quote_amount: 2_000_000,
            token_after: 0,
            fee_lamports: 0,
        };
        let now = OffsetDateTime::now_utc();
        let sale =
            |wallet| LeaderSwap::new(wallet, false, &event, Some(Decimal::from(100)), now).unwrap();
        // $2 at $100 a SOL is 0.02 SOL.
        assert_eq!(sale(HELD).lamports, 20_000_000);
        assert_eq!(sale(HELD).price_usd, Decimal::from(2));
        f.queue(vec![sale(WALLET), sale(HELD), sale(WALLET)]).await;
        assert_eq!(f.sales_waiting, [sale(HELD)]);
        assert_eq!(rx.recv().await, Some(sale(WALLET)));
    }
}
