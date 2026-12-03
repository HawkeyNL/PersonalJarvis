//! The follower: polls the followed and probation wallets for new swaps and
//! queues them for the paper task. Reads only, on the primary RPC.
//!
//! Each wallet is polled on its own cadence: hot (it swapped within the
//! last hour) every 15 s, warm every minute, dormant (quiet for two weeks)
//! every 15 minutes. One poll is one `getSignaturesForAddress` since the
//! last signature seen plus at most [`MAX_TX_PER_POLL`] transactions, within
//! [`POLL_TIMEOUT`]. All copy RPC calls share a daily budget: from 80% on
//! no wallet is polled faster than warm, and once it is spent only the
//! leaders of held copy positions are polled, so their exits follow. A rate
//! limit backs every poll off. The cursor lives in memory: after a restart
//! only swaps younger than the loosest signal age are read again.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use jarvis_market_data::rpc::SignatureInfo;
use jarvis_market_data::swaps::{SwapEvent, WSOL_MINT};
use jarvis_market_data::MarketDataError;
use jarvis_onchain::config::copy_bounds;
use jarvis_onchain::copy::{self as onchain_copy, Activity, WalletStatus};
use jarvis_onchain::profile::CopySettings;
use jarvis_store::Database;
use rust_decimal::Decimal;
use time::{Date, OffsetDateTime};
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{record_queue_full, score, store, LeaderSwap, COPY_STRATEGY_ID, SIGNAL_QUEUE};
use crate::memecoin::{bounded, store as paper_store, MarketSource, PaperHandle};

/// Signatures read per poll ...
pub const POLL_LIMIT: usize = 20;
/// ... and transactions, the newest first.
pub const MAX_TX_PER_POLL: usize = 10;
/// One poll of one wallet, every call included.
pub const POLL_TIMEOUT: StdDuration = StdDuration::from_secs(5);
pub const HOT_EVERY: StdDuration = StdDuration::from_secs(15);
pub const WARM_EVERY: StdDuration = StdDuration::from_secs(60);
pub const DORMANT_EVERY: StdDuration = StdDuration::from_secs(15 * 60);
/// A wallet that swapped this recently is hot.
pub const HOT_WINDOW: time::Duration = time::Duration::minutes(60);
/// Copy RPC calls per UTC day: polling, scoring and the harvest.
pub const DAILY_RPC_BUDGET: u32 = 12_000;
/// From this share of the budget on, hot wallets are polled as warm.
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
        self.roll(now);
        if self.used >= self.limit && !exempt {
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
}

fn utc_day(at: OffsetDateTime) -> Date {
    at.to_offset(time::UtcOffset::UTC).date()
}

/// Shared by the follower and the daily scoring.
pub type SharedBudget = Arc<Mutex<Budget>>;

/// Count one call against `budget`; a poisoned lock spends nothing.
pub(super) fn spend(budget: &SharedBudget, now: OffsetDateTime, exempt: bool) -> bool {
    budget.lock().is_ok_and(|mut b| b.spend(now, exempt))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Hot,
    Warm,
    Dormant,
}

/// A wallet never seen swapping is warm until it is.
pub fn tier(last_swap_at: Option<OffsetDateTime>, now: OffsetDateTime) -> Tier {
    match last_swap_at {
        None => Tier::Warm,
        Some(at) if now - at < HOT_WINDOW => Tier::Hot,
        Some(_) if onchain_copy::activity(last_swap_at, now) == Activity::Active => Tier::Warm,
        Some(_) => Tier::Dormant,
    }
}

pub fn cadence(tier: Tier, throttled: bool) -> StdDuration {
    match (tier, throttled) {
        (Tier::Hot, false) => HOT_EVERY,
        (Tier::Hot, true) | (Tier::Warm, _) => WARM_EVERY,
        (Tier::Dormant, _) => DORMANT_EVERY,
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

/// One poll of `address` since `cursor`, within [`POLL_TIMEOUT`]: the new
/// cursor and the swaps read, in slot order and within a slot in
/// transaction order. Transactions are read oldest first and the cursor
/// moves only past those read, so a poll cut short by its deadline, the
/// budget or a failed read loses nothing; the next one goes on from there.
/// Without a cursor (the first poll after a start) only swaps younger than
/// the loosest signal age are read, and the cursor starts at the newest.
async fn poll(
    source: &dyn MarketSource,
    budget: &SharedBudget,
    address: &str,
    cursor: Option<&str>,
    exempt: bool,
    now: OffsetDateTime,
) -> Result<(Option<String>, Vec<SwapEvent>), PollError> {
    let deadline = Instant::now() + POLL_TIMEOUT;
    if !spend(budget, now, exempt) {
        return Err(PollError::Budget);
    }
    let signatures =
        tokio::time::timeout_at(deadline, source.signatures(address, cursor, POLL_LIMIT))
            .await
            .map_err(|_| PollError::Provider)??;
    if cursor.is_some() && signatures.len() == POLL_LIMIT {
        tracing::info!("memecoin copy: a wallet made more transactions than one poll reads");
    }
    let max_age = i64::try_from(copy_bounds::MAX_SIGNAL_AGE_SECS.1).unwrap_or(i64::MAX);
    let mut read = cursor.map(str::to_owned);
    if cursor.is_none() {
        // A start: begin at the newest, reading only what is still fresh.
        read = signatures.first().map(|s| s.signature.clone());
    }
    let fresh = |s: &&SignatureInfo| {
        s.block_time
            .is_some_and(|at| at >= now.unix_timestamp() - max_age)
    };
    // The list is newest first. After a start the newest fresh ones are
    // read; after that the oldest unread ones.
    let mut wanted: Vec<&SignatureInfo> = match cursor {
        Some(_) => signatures.iter().rev().take(MAX_TX_PER_POLL).collect(),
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
    for info in wanted {
        if info.err.is_none() {
            if !spend(budget, now, exempt) {
                break;
            }
            let swap = source.swap(&info.signature, Some(address));
            match tokio::time::timeout_at(deadline, swap).await {
                Ok(Ok(Some((_, event)))) => events.push(event),
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    let error = PollError::from(error);
                    if events.is_empty() {
                        return Err(error);
                    }
                    break;
                }
                Err(_) => break,
            }
        }
        if cursor.is_some() {
            read = Some(info.signature.clone());
        }
    }
    // Read oldest first; the sort keeps that order within a slot.
    events.sort_by_key(|event| event.slot);
    Ok((read, events))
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

/// A wallet being polled.
#[derive(Debug)]
struct Polled {
    probation: bool,
    /// Polled only for the exits of held positions.
    exits_only: bool,
    cursor: Option<String>,
    last_poll: Option<Instant>,
    last_swap_at: Option<OffsetDateTime>,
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
    sol_usd: Option<(Decimal, Instant)>,
    refreshed_at: Option<Instant>,
    /// The copy strategy's active version and enabled flag, as last read.
    strategy: Option<(u32, bool)>,
    scoring: Option<JoinHandle<()>>,
    /// Sales a full queue refused, sent first next time.
    sales_waiting: Vec<LeaderSwap>,
    /// The UTC day of the last scoring run, or of the last scores read.
    scored_on: Option<Date>,
}

impl Follower {
    pub fn new(
        db: Database,
        source: Arc<dyn MarketSource>,
        handle: Arc<PaperHandle>,
        settings: CopySettings,
        max_position_usd: Decimal,
        tx: mpsc::Sender<LeaderSwap>,
    ) -> Self {
        Self {
            db,
            source,
            handle,
            settings,
            max_position_usd,
            tx,
            budget: Arc::new(Mutex::new(Budget::new(
                DAILY_RPC_BUDGET,
                OffsetDateTime::now_utc(),
            ))),
            polled: BTreeMap::new(),
            backoff: None,
            sol_usd: None,
            refreshed_at: None,
            strategy: None,
            scoring: None,
            sales_waiting: Vec::new(),
            scored_on: None,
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
            for swap in deliver(&self.tx, swaps) {
                // A sale is kept for the next step: it may be a leader's
                // exit. A buy is dropped and recorded.
                match (swap.side, self.strategy) {
                    (jarvis_onchain::copy::Side::Sell, _)
                        if self.sales_waiting.len() < SIGNAL_QUEUE =>
                    {
                        self.sales_waiting.push(swap);
                    }
                    (jarvis_onchain::copy::Side::Buy, Some((version, _))) => {
                        tracing::warn!("memecoin copy: paper queue full; buy dropped");
                        record_queue_full(&self.db, &swap, version).await;
                    }
                    _ => tracing::warn!("memecoin copy: paper queue full; swap dropped"),
                }
            }
        }
    }

    /// Read the wallets to poll: the followed and probation wallets the
    /// owner has not disabled, followed first and best scored first, at
    /// most the profile's `max_polled_wallets`, and the leaders of held
    /// copy positions whatever their state. Cursors are kept.
    async fn refresh(&mut self, now: OffsetDateTime) {
        self.refreshed_at = Some(Instant::now());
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
            let entry = match self.polled.remove(&address) {
                Some(mut known) => {
                    known.probation = probation;
                    known.exits_only = exits_only;
                    known.last_swap_at = known.last_swap_at.max(last_trade_at);
                    known
                }
                None => Polled {
                    probation,
                    exits_only,
                    cursor: None,
                    last_poll: None,
                    last_swap_at: last_trade_at,
                },
            };
            polled.insert(address, entry);
        }
        self.polled = polled;
    }

    /// Start the daily scoring when no wallet was scored today. One run a
    /// UTC day: a run that fails is not retried before the next day, so a
    /// failing provider cannot spend the budget on harvests.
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
        };
        self.scoring = Some(tokio::spawn(score::daily(env)));
    }

    /// The SOL price, read at most every [`SOL_PRICE_TTL`]; `None` when it
    /// cannot be read.
    async fn sol_usd(&mut self) -> Option<Decimal> {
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
            _ => {
                tracing::warn!("memecoin copy: no SOL price; wallets not polled");
                None
            }
        }
    }

    /// Poll every wallet that is due. While paused only the leaders of held
    /// positions are; while the copy strategy cannot enter, those and the
    /// wallets on probation.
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
        let due: Vec<String> = self
            .polled
            .iter()
            .filter(|(address, w)| {
                let wanted = held.contains(*address)
                    || (!paused
                        && !w.exits_only
                        && !self.handle.copy.disabled(address)
                        && (w.probation || entries));
                let every = cadence(tier(w.last_swap_at, now), throttled);
                wanted && w.last_poll.is_none_or(|at| at.elapsed() >= every)
            })
            .map(|(address, _)| address.clone())
            .collect();
        if due.is_empty() {
            return Vec::new();
        }
        let Some(sol_usd) = self.sol_usd().await else {
            return Vec::new();
        };
        self.poll_wallets(&due, &held, sol_usd, now).await
    }

    async fn poll_wallets(
        &mut self,
        due: &[String],
        held: &HashSet<String>,
        sol_usd: Decimal,
        now: OffsetDateTime,
    ) -> Vec<LeaderSwap> {
        let mut out = Vec::new();
        for address in due {
            let Some(w) = self.polled.get_mut(address) else {
                continue;
            };
            let polled = poll(
                self.source.as_ref(),
                &self.budget,
                address,
                w.cursor.as_deref(),
                held.contains(address),
                now,
            );
            // `poll` keeps its own deadline, so a slow provider keeps what
            // was read.
            let outcome = polled.await;
            w.last_poll = Some(Instant::now());
            match outcome {
                Ok((cursor, events)) => {
                    w.cursor = cursor;
                    self.backoff = None;
                    let detected_at = OffsetDateTime::now_utc();
                    for event in &events {
                        let swap =
                            LeaderSwap::new(address, w.probation, event, sol_usd, detected_at);
                        if let Some(mut swap) = swap {
                            swap.exits_only = w.exits_only;
                            w.last_swap_at = w.last_swap_at.max(Some(swap.leader_at));
                            out.push(swap);
                        }
                    }
                }
                Err(PollError::RateLimited(after)) => {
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
                Err(PollError::Budget | PollError::Provider) => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use async_trait::async_trait;
    use jarvis_market_data::dexscreener::Pair;
    use jarvis_market_data::swaps::{Quote, Side};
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
    type Script = Vec<(String, u64, Side)>;

    /// Answers polls from a script and counts every call.
    #[derive(Default)]
    struct Wallets {
        txs: Mutex<BTreeMap<String, Script>>,
        calls: Mutex<Vec<String>>,
        rate_limited: Mutex<bool>,
        block_time: i64,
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
            Ok(Some(Decimal::from(150)))
        }

        async fn signatures(
            &self,
            address: &str,
            until: Option<&str>,
            limit: usize,
        ) -> Result<Vec<SignatureInfo>, MarketDataError> {
            self.calls.lock().unwrap().push(format!("sigs {address}"));
            if *self.rate_limited.lock().unwrap() {
                return Err(MarketDataError::RateLimited {
                    provider: jarvis_market_data::Provider::SolanaRpc(0),
                    retry_after_secs: 60,
                });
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
        ) -> Result<Option<(String, SwapEvent)>, MarketDataError> {
            self.calls.lock().unwrap().push(format!("tx {signature}"));
            let wallet = wallet.unwrap().to_owned();
            let txs = self.txs.lock().unwrap();
            let Some((_, slot, side)) = txs[&wallet].iter().find(|(s, _, _)| s == signature) else {
                return Ok(None);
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
            Ok(Some((wallet, event)))
        }
    }

    fn follower(source: Arc<Wallets>, capacity: usize) -> (Follower, mpsc::Receiver<LeaderSwap>) {
        let (tx, rx) = mpsc::channel(capacity);
        let db = Database::init();
        let settings = CopySettings {
            wallets: Vec::new(),
            max_polled_wallets: 5,
            gates: GateRules::default(),
        };
        let mut f = Follower::new(
            db,
            source,
            Arc::new(PaperHandle::new(true)),
            settings,
            Decimal::from(25),
            tx,
        );
        f.strategy = Some((1_000_004, true));
        (f, rx)
    }

    fn watch(f: &mut Follower, address: &str, probation: bool) {
        f.polled.insert(
            address.to_owned(),
            Polled {
                probation,
                exits_only: false,
                cursor: None,
                last_poll: None,
                last_swap_at: None,
            },
        );
    }

    #[test]
    fn tiers_and_cadence() {
        let now = OffsetDateTime::now_utc();
        assert_eq!(tier(None, now), Tier::Warm);
        assert_eq!(
            tier(Some(now - time::Duration::minutes(59)), now),
            Tier::Hot
        );
        assert_eq!(tier(Some(now - time::Duration::hours(2)), now), Tier::Warm);
        assert_eq!(
            tier(Some(now - time::Duration::days(15)), now),
            Tier::Dormant
        );
        assert_eq!(cadence(Tier::Hot, false), HOT_EVERY);
        assert_eq!(cadence(Tier::Hot, true), WARM_EVERY);
        assert_eq!(cadence(Tier::Warm, false), WARM_EVERY);
        assert_eq!(cadence(Tier::Dormant, true), DORMANT_EVERY);
    }

    #[test]
    fn the_budget_throttles_at_80_percent_and_resets_daily() {
        let now = OffsetDateTime::now_utc();
        let mut budget = Budget::new(10, now);
        for _ in 0..7 {
            assert!(budget.spend(now, false));
        }
        assert!(!budget.throttled(now));
        assert!(budget.spend(now, false));
        assert!(budget.throttled(now));
        assert!(budget.spend(now, false) && budget.spend(now, false));
        assert!(!budget.spend(now, false), "spent");
        assert!(budget.spend(now, true), "held leaders still poll");
        assert_eq!(budget.used(), 11);
        let tomorrow = now + time::Duration::days(1);
        assert!(!budget.throttled(tomorrow));
        assert!(budget.spend(tomorrow, false));
    }

    #[tokio::test]
    async fn a_throttled_budget_polls_hot_wallets_as_warm() {
        let source = Arc::new(Wallets {
            block_time: OffsetDateTime::now_utc().unix_timestamp(),
            ..Wallets::default()
        });
        source
            .txs
            .lock()
            .unwrap()
            .insert(WALLET.into(), vec![(sig(1), 10, Side::Buy)]);
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        let now = OffsetDateTime::now_utc();
        // Polled once: hot, so due again after 15 s.
        assert_eq!(f.poll_due(now).await.len(), 1);
        let w = f.polled.get_mut(WALLET).unwrap();
        assert_eq!(tier(w.last_swap_at, now), Tier::Hot);
        w.last_poll = Some(Instant::now() - HOT_EVERY);
        let calls = source.calls.lock().unwrap().len();
        f.poll_due(now).await;
        assert!(source.calls.lock().unwrap().len() > calls, "hot: polled");
        // At 80% of the budget a hot wallet waits as long as a warm one.
        f.budget.lock().unwrap().used = DAILY_RPC_BUDGET * 8 / 10;
        f.polled.get_mut(WALLET).unwrap().last_poll = Some(Instant::now() - HOT_EVERY);
        let calls = source.calls.lock().unwrap().len();
        f.poll_due(now).await;
        assert_eq!(source.calls.lock().unwrap().len(), calls, "throttled");
        f.polled.get_mut(WALLET).unwrap().last_poll = Some(Instant::now() - WARM_EVERY);
        f.poll_due(now).await;
        assert!(source.calls.lock().unwrap().len() > calls);
        // Spent: only a held position's leader is polled.
        f.budget.lock().unwrap().used = DAILY_RPC_BUDGET;
        watch(&mut f, HELD, false);
        f.polled.get_mut(HELD).unwrap().exits_only = true;
        source
            .txs
            .lock()
            .unwrap()
            .insert(HELD.into(), vec![(sig(2), 11, Side::Sell)]);
        f.handle.copy.set_held_leaders([HELD.to_owned()].into());
        f.polled.get_mut(WALLET).unwrap().last_poll = None;
        let swaps = f.poll_due(now).await;
        assert_eq!(swaps.len(), 1);
        assert_eq!(swaps[0].wallet, HELD);
        assert!(swaps[0].exits_only);
    }

    #[tokio::test]
    async fn polls_read_new_swaps_in_order_and_stop_on_kill_switches() {
        let now = OffsetDateTime::now_utc();
        let source = Arc::new(Wallets {
            block_time: now.unix_timestamp(),
            ..Wallets::default()
        });
        // Newest first: two swaps in slot 12 and one in slot 11.
        let txs: Vec<(String, u64, Side)> = vec![
            (sig(3), 12, Side::Sell),
            (sig(2), 12, Side::Buy),
            (sig(1), 11, Side::Buy),
        ];
        source.txs.lock().unwrap().insert(WALLET.into(), txs);
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, true);
        let swaps = f.poll_due(now).await;
        let order: Vec<(u64, jarvis_onchain::copy::Side)> =
            swaps.iter().map(|s| (s.slot, s.side)).collect();
        use jarvis_onchain::copy::Side as S;
        assert_eq!(order, [(11, S::Buy), (12, S::Buy), (12, S::Sell)]);
        assert!(swaps.iter().all(|s| s.probation));
        // 0.5 SOL at $150 for one token.
        assert_eq!(swaps[0].price_usd, Decimal::from(75));
        assert_eq!(swaps[0].lamports, 500_000_000);
        // The cursor moved: nothing new.
        f.polled.get_mut(WALLET).unwrap().last_poll = None;
        assert!(f.poll_due(now).await.is_empty());

        // A paused trader polls only held leaders; so does a disabled wallet.
        f.polled.get_mut(WALLET).unwrap().last_poll = None;
        f.handle.pause_now();
        let calls = source.calls.lock().unwrap().len();
        assert!(f.poll_due(now).await.is_empty());
        assert_eq!(source.calls.lock().unwrap().len(), calls);
    }

    #[tokio::test]
    async fn a_disabled_wallet_or_strategy_is_not_polled_for_entries() {
        let now = OffsetDateTime::now_utc();
        let source = Arc::new(Wallets {
            block_time: now.unix_timestamp(),
            ..Wallets::default()
        });
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        f.handle.copy.disable_now(WALLET);
        f.poll_due(now).await;
        assert!(source.calls.lock().unwrap().is_empty());
        f.handle.copy.clear_disabled(WALLET);
        f.handle.disable_now(COPY_STRATEGY_ID);
        f.poll_due(now).await;
        assert!(source.calls.lock().unwrap().is_empty());
        // A probation wallet is still shadowed.
        f.polled.get_mut(WALLET).unwrap().probation = true;
        f.poll_due(now).await;
        assert_eq!(source.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_first_poll_skips_old_swaps_and_a_rate_limit_backs_off() {
        let now = OffsetDateTime::now_utc();
        let source = Arc::new(Wallets {
            block_time: now.unix_timestamp() - 600,
            ..Wallets::default()
        });
        source
            .txs
            .lock()
            .unwrap()
            .insert(WALLET.into(), vec![(sig(1), 10, Side::Buy)]);
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        // Ten minutes old after a restart: not read, but the cursor is set.
        assert!(f.poll_due(now).await.is_empty());
        assert_eq!(*source.calls.lock().unwrap(), [format!("sigs {WALLET}")]);
        assert_eq!(f.polled[WALLET].cursor, Some(sig(1)));

        *source.rate_limited.lock().unwrap() = true;
        f.polled.get_mut(WALLET).unwrap().last_poll = None;
        f.poll_due(now).await;
        let (until, step) = f.backoff.unwrap();
        assert_eq!(step, StdDuration::from_secs(60));
        assert!(until > Instant::now());
        f.polled.get_mut(WALLET).unwrap().last_poll = None;
        let calls = source.calls.lock().unwrap().len();
        f.poll_due(now).await;
        assert_eq!(source.calls.lock().unwrap().len(), calls, "backing off");
    }

    #[tokio::test]
    async fn at_most_ten_transactions_per_poll_and_none_skipped() {
        let now = OffsetDateTime::now_utc();
        let source = Arc::new(Wallets {
            block_time: now.unix_timestamp(),
            ..Wallets::default()
        });
        let txs: Vec<(String, u64, Side)> = (0..15)
            .rev()
            .map(|n| (sig(n + 1), n as u64, Side::Buy))
            .collect();
        source.txs.lock().unwrap().insert(WALLET.into(), txs);
        let (mut f, _rx) = follower(source.clone(), 8);
        watch(&mut f, WALLET, false);
        // After a start: the newest ten.
        let swaps = f.poll_due(now).await;
        let slots: Vec<u64> = swaps.iter().map(|s| s.slot).collect();
        assert_eq!(slots, (5..15).collect::<Vec<_>>());
        // Later: the oldest unread ten, then the rest; none is skipped.
        let more: Vec<(String, u64, Side)> = (15..30)
            .rev()
            .map(|n| (sig(n + 1), n as u64, Side::Buy))
            .collect();
        source
            .txs
            .lock()
            .unwrap()
            .get_mut(WALLET)
            .unwrap()
            .splice(0..0, more);
        let mut slots = Vec::new();
        for _ in 0..3 {
            f.polled.get_mut(WALLET).unwrap().last_poll = None;
            slots.extend(f.poll_due(now).await.iter().map(|s| s.slot));
        }
        assert_eq!(slots, (15..30).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_full_queue_hands_the_swap_back() {
        let source = Arc::new(Wallets::default());
        let (f, mut rx) = follower(source, 1);
        let event = SwapEvent {
            signature: sig(1),
            slot: 1,
            block_time: Some(OffsetDateTime::now_utc().unix_timestamp()),
            mint: MINT.into(),
            side: Side::Buy,
            token_amount: 1_000_000,
            token_decimals: 6,
            quote: Quote::Usdc,
            quote_amount: 2_000_000,
            token_after: 1_000_000,
            fee_lamports: 0,
        };
        let swap = LeaderSwap::new(
            WALLET,
            false,
            &event,
            Decimal::from_str("100").unwrap(),
            OffsetDateTime::now_utc(),
        )
        .unwrap();
        // $2 at $100 a SOL is 0.02 SOL.
        assert_eq!(swap.lamports, 20_000_000);
        assert_eq!(swap.price_usd, Decimal::from(2));
        let dropped = deliver(&f.tx, vec![swap.clone(), swap.clone()]);
        assert_eq!(dropped, std::slice::from_ref(&swap));
        assert_eq!(rx.recv().await, Some(swap));
    }
}
