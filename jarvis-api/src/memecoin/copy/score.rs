//! The daily copy-wallet scoring: add the owner's seed wallets, harvest
//! candidates from recent winners, rescore every wallet through the gates
//! of [`jarvis_onchain::copy`], and move wallets along candidate, probation,
//! followed and dropped. It shares the follower's RPC budget but keeps
//! [`POLL_RESERVE`] of it for polling, uses at most [`SCORE_MAX_CALLS`],
//! makes about one call a second, and stops at the first rate limit.
//!
//! The insider gate gets no data yet: no wallet's created mints or plain
//! transfers in are read, so it passes every wallet
//! ([`INSIDER_GATE_EVALUATED`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use jarvis_market_data::MarketDataError;
use jarvis_onchain::copy::{
    self as onchain_copy, CopyTrade, DropReason, FollowRecord, History, Launch, Probation, Ranked,
    ShadowSignal, Side, Swap, WalletSource, WalletStatus,
};
use jarvis_onchain::profile::CopySettings;
use jarvis_onchain::signals::{self, Series, SignalId};
use jarvis_store::Database;
use rust_decimal::Decimal;
use time::OffsetDateTime;

use super::follower::{SharedBudget, DAILY_RPC_BUDGET};
use super::scored_swap;
use super::store::{self, Outcome, Signal, Wallet, WalletStats};
use crate::memecoin::store::{self as paper_store, Trip};
use crate::memecoin::{
    announce, bounded, fetch_pairs, is_mint, main_pair, MarketSource, TickStats, TxSwap,
};
use crate::realtime::Hub;
use jarvis_client_core::realtime::Event;

/// Candidates kept at most.
pub const MAX_CANDIDATES: usize = 50;
/// Winners whose pools are read per harvest ...
pub const HARVEST_MINTS: usize = 5;
/// ... the transactions read per pool ...
pub const HARVEST_TXS: usize = 100;
/// ... and the winners a wallet must have bought.
pub const MIN_WINNERS: usize = 2;
/// A winner rose this much over the last 24 hours.
pub const MIN_RISE_BPS: i64 = 5_000;
/// New transactions read per scored wallet a day, the newest first; the
/// swaps read before are kept in memory, so the history deepens daily. It
/// is a sample: on a day with more new transactions the older ones are
/// skipped.
pub const SCORE_TXS: usize = 100;
/// Signature pages of 1,000 read per wallet to reach back over the window.
const HISTORY_PAGES: usize = 3;
/// Swaps kept per wallet.
const MAX_CACHED_SWAPS: usize = 2_000;
/// RPC calls a day's scoring and harvest use at most ...
pub const SCORE_MAX_CALLS: u32 = 2_500;
/// ... and they leave this much of the daily budget to polling.
pub const POLL_RESERVE: u32 = DAILY_RPC_BUDGET - 4_000;
/// One call per this, so scoring never floods the shared provider.
pub const PACE: StdDuration = StdDuration::from_secs(1);
/// A candidate the gates rejected is not scored again for this long, and
/// a discovered one is then removed, so rejected ones cannot fill the
/// candidate list.
const REJECTED_REST: time::Duration = time::Duration::days(7);
/// The insider gate's creator and transfer data are not read yet.
pub const INSIDER_GATE_EVALUATED: bool = false;
const CALL_TIMEOUT: StdDuration = StdDuration::from_secs(10);
/// Pages of candidate decisions read for the harvest.
const CANDIDATE_PAGES: usize = 10;
const CHANGED_BY: &str = "copy-score";

/// Each scored wallet's swaps and its newest signature read, kept between
/// daily runs.
// ponytail: in memory only, so a restart reads each wallet's newest
// transactions again; persist it if the history must survive restarts.
pub type HistoryCache = Arc<Mutex<HashMap<String, CachedHistory>>>;

#[derive(Debug, Clone, Default)]
pub struct CachedHistory {
    newest: Option<String>,
    swaps: Vec<Swap>,
}

pub(super) struct ScoreEnv {
    pub db: Database,
    pub source: Arc<dyn MarketSource>,
    pub budget: SharedBudget,
    pub settings: CopySettings,
    pub max_position_usd: Decimal,
    pub history: HistoryCache,
    /// [`PACE`]; zero in tests.
    pub pace: StdDuration,
    /// Told when a wallet changes status.
    pub events: Option<Hub>,
}

/// RPC calls this run may still make.
struct Calls<'a> {
    budget: &'a SharedBudget,
    used: u32,
    pace: Option<tokio::time::Interval>,
    /// A rate limit was hit: no more calls this run.
    stopped: bool,
}

impl<'a> Calls<'a> {
    fn new(budget: &'a SharedBudget, pace: StdDuration) -> Self {
        Self {
            budget,
            used: 0,
            pace: (!pace.is_zero()).then(|| tokio::time::interval(pace)),
            stopped: false,
        }
    }

    async fn take(&mut self, now: OffsetDateTime) -> bool {
        let allowed = !self.stopped
            && self.used < SCORE_MAX_CALLS
            && self
                .budget
                .lock()
                .is_ok_and(|mut b| b.spend_keeping(now, POLL_RESERVE, false));
        if !allowed {
            return false;
        }
        if let Some(pace) = self.pace.as_mut() {
            pace.tick().await;
        }
        self.used += 1;
        true
    }

    /// Stop the run on a rate limit.
    fn failed(&mut self, error: &MarketDataError) {
        if matches!(
            error,
            MarketDataError::RateLimited { .. } | MarketDataError::Status { status: 429, .. }
        ) {
            tracing::warn!("memecoin copy: scoring rate limited; stopped for today");
            self.stopped = true;
        }
    }
}

/// One day's run. Each step is best effort: what fails is logged and
/// skipped, and nothing changes for a wallet that could not be read.
pub(super) async fn daily(env: ScoreEnv) {
    let now = OffsetDateTime::now_utc();
    let mut calls = Calls::new(&env.budget, env.pace);
    // Owner seeds skip the harvest, not the gates.
    for wallet in &env.settings.wallets {
        let add = store::add_wallet(&env.db, wallet, WalletSource::Owner, "profile");
        let _ = bounded("copy wallet", add).await;
    }
    harvest(&env, &mut calls, now).await;
    score_all(&env, &mut calls, now).await;
    tracing::info!(calls = calls.used, "memecoin copy: wallets scored");
}

/// Mints that passed the hard filter in the last day.
async fn passed_mints(db: &Database, now: OffsetDateTime) -> BTreeSet<String> {
    let mut passed = BTreeSet::new();
    let mut before: Option<(OffsetDateTime, String)> = None;
    for _ in 0..CANDIDATE_PAGES {
        let cursor = before.as_ref().map(|(at, id)| (*at, id.as_str()));
        let page = paper_store::recent_candidates(db, paper_store::MAX_LIST, cursor);
        let Ok((rows, more)) = bounded("candidates", page).await else {
            break;
        };
        let Some(last) = rows.last() else {
            break;
        };
        before = Some((last.observed_at, last.id.clone()));
        let old = last.observed_at < now - time::Duration::days(1);
        passed.extend(
            rows.into_iter()
                .filter(|r| r.reason.is_none() && r.observed_at >= now - time::Duration::days(1))
                .map(|r| r.mint),
        );
        if !more || old {
            break;
        }
    }
    passed
}

/// What `mint` did over the last 24 hours, from our own observations.
async fn rise_24h(db: &Database, mint: &str, now: OffsetDateTime) -> Option<i64> {
    let stored = paper_store::load_series(db, mint, now, paper_store::MAX_SERIES_POINTS);
    let points = bounded("series", stored)
        .await
        .ok()?
        .iter()
        .map(paper_store::Observation::point)
        .collect();
    let series = Series {
        pool_created_at: OffsetDateTime::UNIX_EPOCH,
        points,
    };
    signals::compute(SignalId::Return24h, &series, now)
}

/// Add as candidates the wallets that bought at least [`MIN_WINNERS`] of
/// the day's winners: mints that passed the filter and rose at least
/// [`MIN_RISE_BPS`], read from up to [`HARVEST_TXS`] of their main pool's
/// transactions. At most [`MAX_CANDIDATES`] candidates are kept.
async fn harvest(env: &ScoreEnv, calls: &mut Calls<'_>, now: OffsetDateTime) {
    let Ok(wallets) = bounded("copy wallets", store::list_wallets(&env.db)).await else {
        return;
    };
    let candidates = wallets
        .iter()
        .filter(|w| w.status == WalletStatus::Candidate)
        .count();
    if candidates >= MAX_CANDIDATES {
        return;
    }
    let mut winners = Vec::new();
    for mint in passed_mints(&env.db, now).await {
        if let Some(rise) = rise_24h(&env.db, &mint, now).await {
            if rise >= MIN_RISE_BPS {
                winners.push((rise, mint));
            }
        }
    }
    winners.sort_by(|a, b| b.cmp(a));
    winners.truncate(HARVEST_MINTS);
    let mints: Vec<&str> = winners.iter().map(|(_, m)| m.as_str()).collect();
    let pairs = fetch_pairs(env.source.as_ref(), &mints, &mut TickStats::default()).await;
    let mut bought: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    'mints: for mint in mints {
        let Some(pool) = main_pair(&pairs, mint).map(|p| p.pair_address.clone()) else {
            continue;
        };
        if !calls.take(now).await {
            break;
        }
        let signatures = env.source.signatures(&pool, None, None, HARVEST_TXS);
        let signatures = match tokio::time::timeout(CALL_TIMEOUT, signatures).await {
            Ok(Ok(signatures)) => signatures,
            Ok(Err(error)) => {
                calls.failed(&error);
                continue;
            }
            Err(_) => continue,
        };
        for info in signatures.iter().filter(|s| s.err.is_none()) {
            if !calls.take(now).await {
                break 'mints;
            }
            let swap = env.source.swap(&info.signature, None);
            match tokio::time::timeout(CALL_TIMEOUT, swap).await {
                Ok(Ok(TxSwap::Swap(wallet, event))) => {
                    if event.mint == mint && event.side == jarvis_market_data::swaps::Side::Buy {
                        bought.entry(wallet).or_default().insert(mint);
                    }
                }
                Ok(Err(error)) => calls.failed(&error),
                _ => {}
            }
        }
    }
    let mut new: Vec<(usize, String)> = bought
        .into_iter()
        .filter(|(wallet, mints)| mints.len() >= MIN_WINNERS && is_mint(wallet))
        .map(|(wallet, mints)| (mints.len(), wallet))
        .collect();
    new.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    // A wallet already stored, dropped ones included, is not added again.
    let mut room = MAX_CANDIDATES - candidates;
    for (_, wallet) in new {
        if room == 0 {
            break;
        }
        let add = store::add_wallet(&env.db, &wallet, WalletSource::Discovered, "harvest");
        if bounded("copy wallet", add).await == Ok(true) {
            room -= 1;
        }
    }
}

/// The wallet's swaps in the window, oldest first: those read on earlier
/// days and up to [`SCORE_TXS`] of its newest transactions since, found by
/// paging its signatures back to the window start. `None` when the budget
/// ran out or a rate limit stopped the run, `Some(Err)` when the provider
/// failed.
async fn history(
    env: &ScoreEnv,
    calls: &mut Calls<'_>,
    address: &str,
    now: OffsetDateTime,
) -> Option<Result<Vec<Swap>, ()>> {
    let since = (now - onchain_copy::WINDOW).unix_timestamp();
    let cached = env
        .history
        .lock()
        .ok()
        .and_then(|cache| cache.get(address).cloned())
        .unwrap_or_default();
    let mut found = Vec::new();
    let mut before: Option<String> = None;
    for _ in 0..HISTORY_PAGES {
        if !calls.take(now).await {
            return None;
        }
        let page = env.source.signatures(
            address,
            before.as_deref(),
            cached.newest.as_deref(),
            jarvis_market_data::rpc::MAX_SIGNATURES_PER_CALL,
        );
        let page = match tokio::time::timeout(CALL_TIMEOUT, page).await {
            Ok(Ok(page)) => page,
            Ok(Err(error)) => {
                calls.failed(&error);
                return if calls.stopped { None } else { Some(Err(())) };
            }
            Err(_) => return Some(Err(())),
        };
        let full = page.len() == jarvis_market_data::rpc::MAX_SIGNATURES_PER_CALL;
        let reached = page
            .last()
            .is_some_and(|s| s.block_time.is_some_and(|at| at <= since));
        before = page.last().map(|s| s.signature.clone());
        found.extend(page);
        if !full || reached {
            break;
        }
    }
    // The history is a sample: the newest new transactions are read and
    // the cursor moves past all of them; older new ones beyond SCORE_TXS
    // are skipped for good. The cache only changes once all were read.
    let newest = found.first().map(|s| s.signature.clone()).or(cached.newest);
    // The newest new ones, read oldest first.
    let mut wanted: Vec<_> = found
        .iter()
        .filter(|s| s.err.is_none() && s.block_time.is_some_and(|at| at > since))
        .take(SCORE_TXS)
        .collect();
    wanted.reverse();
    let mut swaps = cached.swaps;
    for info in wanted {
        if !calls.take(now).await {
            return None;
        }
        let swap = env.source.swap(&info.signature, Some(address));
        match tokio::time::timeout(CALL_TIMEOUT, swap).await {
            Ok(Ok(TxSwap::Swap(_, event))) => swaps.extend(scored_swap(&event)),
            Ok(Ok(TxSwap::NotSwap | TxSwap::Missing)) => {}
            Ok(Err(error)) => {
                calls.failed(&error);
                return if calls.stopped { None } else { Some(Err(())) };
            }
            Err(_) => return Some(Err(())),
        }
    }
    let window_start = now - onchain_copy::WINDOW;
    swaps.retain(|s| s.at > window_start);
    // Oldest first: the sort is stable, so read order holds within a slot.
    swaps.sort_by_key(|s| s.slot);
    if swaps.len() > MAX_CACHED_SWAPS {
        swaps.drain(..swaps.len() - MAX_CACHED_SWAPS);
    }
    if let Ok(mut cache) = env.history.lock() {
        cache.insert(
            address.to_owned(),
            CachedHistory {
                newest,
                swaps: swaps.clone(),
            },
        );
    }
    Some(Ok(swaps))
}

/// When each traded mint's first pool was created, from DexScreener (no
/// RPC). A mint without one counts as a launch buy.
// ponytail: the creation slot is not known, so only the launch-age check
// applies; read the pool's first transaction if the slot check matters.
async fn launches(env: &ScoreEnv, swaps: &[Swap]) -> BTreeMap<String, Launch> {
    let mints: BTreeSet<&str> = swaps.iter().map(|s| s.mint.as_str()).collect();
    let mints: Vec<&str> = mints.into_iter().collect();
    let pairs = fetch_pairs(env.source.as_ref(), &mints, &mut TickStats::default()).await;
    let mut launches = BTreeMap::new();
    for pair in pairs.iter().filter(|p| p.chain_id == "solana") {
        let Some(at) = pair
            .pair_created_at
            .and_then(|ms| OffsetDateTime::from_unix_timestamp(ms / 1_000).ok())
        else {
            continue;
        };
        let launch = launches
            .entry(pair.base_token.address.clone())
            .or_insert(Launch { at, slot: 0 });
        launch.at = launch.at.min(at);
    }
    launches
}

/// Our closed paper copies of the wallet, oldest first.
pub(crate) fn copy_trades(signals: &[Signal], trips: &HashMap<&str, &Trip>) -> Vec<CopyTrade> {
    let mut copies: Vec<CopyTrade> = signals
        .iter()
        .filter(|s| s.side == Side::Buy)
        .filter_map(|s| match &s.outcome {
            Outcome::Entered { trip_id } => Some(trip_id.as_str()),
            _ => None,
        })
        .filter_map(|trip_id| {
            let trip = trips.get(trip_id)?;
            let close = trip.close.as_ref()?;
            let leader_sold_at = signals
                .iter()
                .filter(|s| s.side == Side::Sell)
                .find(|s| matches!(&s.outcome, Outcome::Entered { trip_id: t } if t == trip_id))
                .map(|s| s.leader_at);
            Some(CopyTrade {
                mint: trip.mint.clone(),
                filled_at: trip.opened_at,
                net_pnl_usd: close.net_pnl_usd,
                rug_exit: close.exit_reason == "rug_exit",
                leader_sold_at,
            })
        })
        .collect();
    copies.sort_by_key(|c| c.filled_at);
    copies
}

/// A shadow signal seen at or after `since`, if given.
fn shadow_since(signal: &Signal, since: Option<OffsetDateTime>) -> bool {
    signal.outcome == Outcome::Shadow && since.is_none_or(|at| signal.detected_at >= at)
}

/// Each shadow buy seen since `since` closed by a later shadow sale of the
/// same mint, as the return copying it would have made and its lateness.
fn shadow_signals(signals: &[Signal], since: Option<OffsetDateTime>) -> Vec<ShadowSignal> {
    let shadows: Vec<&Signal> = signals.iter().filter(|s| shadow_since(s, since)).collect();
    shadows
        .iter()
        .enumerate()
        .filter(|(_, s)| s.side == Side::Buy)
        .filter_map(|(i, buy)| {
            let sale = shadows[i + 1..].iter().find(|s| s.mint == buy.mint)?;
            if sale.side != Side::Sell {
                return None;
            }
            let (paid, got) = (buy.our_price_usd?, sale.our_price_usd?);
            let ret = got
                .checked_sub(paid)?
                .checked_mul(Decimal::from(10_000))?
                .checked_div(paid)?;
            Some(ShadowSignal {
                copy_return_bps: rust_decimal::prelude::ToPrimitive::to_i64(&ret.trunc())?
                    .clamp(onchain_copy::MIN_STORED_BPS, onchain_copy::MAX_STORED_BPS),
                lateness_bps: buy.lateness_bps?,
            })
        })
        .collect()
}

fn median(mut values: Vec<i64>) -> Option<i64> {
    values.sort_unstable();
    let n = values.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => Some(values[n / 2]),
        _ => Some(((i128::from(values[n / 2 - 1]) + i128::from(values[n / 2])) / 2) as i64),
    }
}

/// Net result, worst drawdown from a peak and the current losing streak of
/// our copies.
fn copy_results(copies: &[CopyTrade]) -> (Decimal, Decimal, u64) {
    let (mut total, mut peak, mut worst, mut streak) =
        (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO, 0);
    for copy in copies {
        total = total.saturating_add(copy.net_pnl_usd);
        peak = peak.max(total);
        worst = worst.max(peak.saturating_sub(total));
        streak = if copy.net_pnl_usd < Decimal::ZERO {
            streak + 1
        } else {
            0
        };
    }
    (total, worst, streak)
}

/// What one wallet's scoring found.
struct Scored {
    address: String,
    status: WalletStatus,
    /// When the wallet last changed, as read: its status moves only while
    /// it is still unchanged.
    changed_at: OffsetDateTime,
    score: Result<Decimal, onchain_copy::Reject>,
    copies: Vec<CopyTrade>,
    leader_trips: Vec<onchain_copy::RoundTrip>,
    shadows: Vec<ShadowSignal>,
    swaps: Vec<Swap>,
    last_swap_at: Option<OffsetDateTime>,
}

/// The status changes the scores call for. Followed and probation wallets
/// hit by a drop rule are dropped, and so is an inactive candidate. A
/// wallet failing the gates goes back to candidate. A probation wallet
/// whose shadow copies work is followed, one whose copies do not goes back
/// to candidate. Of each cluster only the best scored wallet stays. Free
/// polling slots go to the best scored candidates that pass, on probation.
fn decide(
    scored: &[Scored],
    unscored_polled: usize,
    max_polled: usize,
    max_position_usd: Decimal,
    gates: onchain_copy::GateRules,
    now: OffsetDateTime,
) -> Vec<(String, WalletStatus, Option<DropReason>)> {
    let mut next: Vec<(WalletStatus, Option<DropReason>)> = scored
        .iter()
        .map(|s| {
            let record = FollowRecord {
                copies: &s.copies,
                leader_trips: &s.leader_trips,
                last_swap_at: s.last_swap_at,
            };
            match s.status {
                WalletStatus::Followed | WalletStatus::Probation => {
                    if let Some(reason) =
                        onchain_copy::drop_reason(&record, max_position_usd, gates, now)
                    {
                        (WalletStatus::Dropped, Some(reason))
                    } else if s.score.is_err() {
                        (WalletStatus::Candidate, None)
                    } else if s.status == WalletStatus::Probation {
                        match onchain_copy::probation(&s.shadows) {
                            Probation::Follow => (WalletStatus::Followed, None),
                            Probation::Fail => (WalletStatus::Candidate, None),
                            Probation::Pending => (WalletStatus::Probation, None),
                        }
                    } else {
                        (WalletStatus::Followed, None)
                    }
                }
                WalletStatus::Candidate
                    if onchain_copy::activity(s.last_swap_at, now)
                        == onchain_copy::Activity::Inactive =>
                {
                    (WalletStatus::Dropped, Some(DropReason::Inactive))
                }
                status => (status, None),
            }
        })
        .collect();
    let active =
        |status: WalletStatus| matches!(status, WalletStatus::Followed | WalletStatus::Probation);
    let ranked: Vec<Ranked> = scored
        .iter()
        .zip(&next)
        .filter(|(_, (status, _))| active(*status))
        .map(|(s, _)| Ranked {
            wallet: &s.address,
            score: s.score.unwrap_or(Decimal::MIN),
            swaps: &s.swaps,
        })
        .collect();
    let clustered = onchain_copy::clustered(&ranked);
    for (s, n) in scored.iter().zip(next.iter_mut()) {
        if clustered.contains(&s.address) {
            *n = (WalletStatus::Dropped, Some(DropReason::Clustered));
        }
    }
    let polled = unscored_polled + next.iter().filter(|(status, _)| active(*status)).count();
    let mut ready: Vec<usize> = (0..scored.len())
        .filter(|&i| {
            next[i].0 == WalletStatus::Candidate && scored[i].status == WalletStatus::Candidate
        })
        .filter(|&i| scored[i].score.is_ok())
        .collect();
    ready.sort_by(|&a, &b| scored[b].score.ok().cmp(&scored[a].score.ok()));
    for i in ready.into_iter().take(max_polled.saturating_sub(polled)) {
        next[i] = (WalletStatus::Probation, None);
    }
    scored
        .iter()
        .zip(next)
        .filter(|(s, (status, _))| *status != s.status)
        .map(|(s, (status, reason))| (s.address.clone(), status, reason))
        .collect()
}

/// Rescore every wallet that is not dropped or disabled by the owner:
/// followed first, then probation, then candidates by score, while the
/// budget lasts. Then apply [`decide`].
async fn score_all(env: &ScoreEnv, calls: &mut Calls<'_>, now: OffsetDateTime) {
    let gates = match super::gates(&env.db, env.settings.gates).await {
        Ok(gates) => gates,
        Err(reason) => {
            tracing::warn!(
                reason,
                "memecoin copy: copy version unreadable; scoring skipped"
            );
            return;
        }
    };
    let Ok(wallets) = bounded("copy wallets", store::list_wallets(&env.db)).await else {
        return;
    };
    let Ok(trips) = bounded("trips", paper_store::load_trips(&env.db)).await else {
        return;
    };
    let trips: HashMap<&str, &Trip> = trips.iter().map(|t| (t.id.as_str(), t)).collect();
    let rank = |w: &Wallet| match w.status {
        WalletStatus::Followed => 0,
        WalletStatus::Probation => 1,
        _ => 2,
    };
    let mut order: Vec<&Wallet> = Vec::new();
    for wallet in wallets
        .iter()
        .filter(|w| w.status != WalletStatus::Dropped && !w.disabled_by_owner)
    {
        // A candidate the gates rejected rests; a discovered one rejected
        // that long ago is removed and may be harvested again later.
        let rejected_at = wallet
            .stats
            .scored_at
            .filter(|_| wallet.status == WalletStatus::Candidate && wallet.stats.score.is_none());
        match rejected_at {
            Some(at) if now - at < REJECTED_REST => {}
            Some(_) if wallet.source == WalletSource::Discovered => {
                let remove = store::remove_candidate(&env.db, &wallet.address, wallet.seen());
                let _ = bounded("copy wallet", remove).await;
            }
            _ => order.push(wallet),
        }
    }
    if let Ok(mut cache) = env.history.lock() {
        cache.retain(|address, _| order.iter().any(|w| w.address == *address));
    }
    order.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then(b.stats.score.cmp(&a.stats.score))
            .then(a.address.cmp(&b.address))
    });
    let mut scored = Vec::new();
    for wallet in order {
        let swaps = match history(env, calls, &wallet.address, now).await {
            None => break,
            Some(Err(())) => continue,
            Some(Ok(swaps)) => swaps,
        };
        let launches = launches(env, &swaps).await;
        let evaluation = onchain_copy::evaluate(
            &History {
                swaps: &swaps,
                launches: &launches,
                // ponytail: creators and plain transfers in are not read yet
                // (INSIDER_GATE_EVALUATED), so the insider gate passes; read
                // mint creators to add it.
                created: &BTreeSet::new(),
                transfers_in: &[],
            },
            gates,
            now,
        );
        let since = now - onchain_copy::WINDOW;
        let signals =
            store::list_signals(&env.db, Some(&wallet.address), since, store::MAX_SIGNALS);
        let Ok(signals) = bounded("copy signals", signals).await else {
            continue;
        };
        let copies = copy_trades(&signals, &trips);
        // Probation counts the shadows since it began (the wallet's last
        // change), so a wallet the owner enabled again starts over.
        let since = (wallet.status == WalletStatus::Probation).then_some(wallet.changed_at);
        let shadows = shadow_signals(&signals, since);
        let (net, drawdown, streak) = copy_results(&copies);
        let lateness = signals
            .iter()
            .filter(|s| s.side == Side::Buy && !matches!(s.outcome, Outcome::Skipped(_)))
            .filter_map(|s| s.lateness_bps)
            .collect();
        let last_swap_at = swaps
            .iter()
            .map(|s| s.at)
            .max()
            .max(wallet.stats.last_trade_at);
        let st = &evaluation.stats;
        let stats = WalletStats {
            score: evaluation.verdict.ok(),
            round_trips: st.round_trips as u64,
            mints: st.mints as u64,
            active_days: st.active_days as u64,
            losing_streak: streak,
            shadow_signals: signals
                .iter()
                .filter(|s| s.side == Side::Buy && shadow_since(s, since))
                .count() as u64,
            median_hold_secs: st.median_hold_secs,
            median_return_bps: st.median_return_bps,
            median_lateness_bps: median(lateness),
            net_pnl_usd: (!copies.is_empty()).then_some(net),
            max_drawdown_usd: (!copies.is_empty()).then_some(drawdown),
            profit_factor: st.profit_factor,
            last_trade_at: last_swap_at,
            scored_at: Some(now),
        };
        // An owner's disable or enable, or Claude's drop or pause, since the
        // wallets were read wins: such a wallet is left alone this run.
        let record = store::record_stats(&env.db, &wallet.address, &stats, wallet.seen());
        if !matches!(bounded("copy wallet", record).await, Ok(true)) {
            continue;
        }
        scored.push(Scored {
            address: wallet.address.clone(),
            status: wallet.status,
            changed_at: wallet.changed_at,
            score: evaluation.verdict,
            copies,
            leader_trips: onchain_copy::round_trips(&swaps),
            shadows,
            swaps,
            last_swap_at,
        });
    }
    // Followed and probation wallets the budget left unscored keep their
    // slots.
    let unscored_polled = wallets
        .iter()
        .filter(|w| matches!(w.status, WalletStatus::Followed | WalletStatus::Probation))
        .filter(|w| !w.disabled_by_owner && !scored.iter().any(|s| s.address == w.address))
        .count();
    let changes = decide(
        &scored,
        unscored_polled,
        env.settings.max_polled_wallets,
        env.max_position_usd,
        gates,
        now,
    );
    let mut moved = false;
    for (address, status, reason) in changes {
        let Some(seen) = scored
            .iter()
            .find(|s| s.address == address)
            .map(|s| store::Seen {
                status: s.status,
                changed_at: s.changed_at,
            })
        else {
            continue;
        };
        let set = store::set_status_seen(&env.db, &address, status, reason, CHANGED_BY, seen);
        let set = matches!(bounded("copy wallet", set).await, Ok(true));
        tracing::info!(
            status = status.as_str(),
            reason = reason.map(DropReason::as_str),
            applied = set,
            "memecoin copy: wallet moved"
        );
        moved |= set;
    }
    if moved {
        announce(env.events.as_ref(), Event::MemeCopyWalletChanged {});
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use async_trait::async_trait;
    use jarvis_market_data::dexscreener::Pair;
    use jarvis_market_data::rpc::SignatureInfo;
    use jarvis_market_data::swaps::{self as swaps, Quote, SwapEvent};
    use jarvis_onchain::copy::{GateRules, Reject};
    use jarvis_onchain::types::TokenSnapshot;

    use super::super::follower::Budget;
    use super::super::store::SkipReason;
    use super::*;

    /// One scripted swap: its mint, side, slot and block time.
    #[derive(Clone)]
    struct Tx {
        signature: String,
        wallet: String,
        mint: String,
        side: swaps::Side,
        slot: u64,
        at: i64,
        lamports: u128,
    }

    /// Answers signature lists (newest first, paged) and transactions from
    /// a script, and pools for any mint created a month ago.
    #[derive(Default)]
    struct Chain {
        /// Per address (wallet or pool), newest first.
        txs: Mutex<HashMap<String, Vec<Tx>>>,
        reads: Mutex<usize>,
        rate_limited: Mutex<bool>,
    }

    impl Chain {
        fn add(&self, address: &str, tx: Tx) {
            let mut txs = self.txs.lock().unwrap();
            let list = txs.entry(address.to_owned()).or_default();
            list.push(tx);
            list.sort_by_key(|t| std::cmp::Reverse(t.slot));
        }
    }

    #[async_trait]
    impl MarketSource for Chain {
        async fn pairs(&self, mints: &[&str]) -> Result<Vec<Pair>, MarketDataError> {
            let created = (OffsetDateTime::now_utc() - time::Duration::days(60)).unix_timestamp();
            Ok(mints
                .iter()
                .map(|m| {
                    serde_json::from_value(serde_json::json!({
                        "chainId": "solana", "dexId": "raydium", "pairAddress": format!("pool-{m}"),
                        "baseToken": {"address": m}, "quoteToken": {"address": "q"},
                        "priceUsd": "1", "liquidity": {"usd": "100000"},
                        "pairCreatedAt": created * 1000,
                    }))
                    .unwrap()
                })
                .collect())
        }

        async fn entry_snapshot(
            &self,
            _: &Pair,
            _: Decimal,
            _: OffsetDateTime,
        ) -> Result<TokenSnapshot, MarketDataError> {
            Err(MarketDataError::NotFound("snapshot"))
        }

        async fn signatures(
            &self,
            address: &str,
            before: Option<&str>,
            until: Option<&str>,
            limit: usize,
        ) -> Result<Vec<SignatureInfo>, MarketDataError> {
            if *self.rate_limited.lock().unwrap() {
                return Err(MarketDataError::RateLimited {
                    provider: jarvis_market_data::Provider::SolanaRpc(0),
                    retry_after_secs: 60,
                });
            }
            let txs = self.txs.lock().unwrap();
            let list = txs.get(address).cloned().unwrap_or_default();
            let start = before
                .and_then(|b| list.iter().position(|t| t.signature == b))
                .map_or(0, |i| i + 1);
            Ok(list[start..]
                .iter()
                .take_while(|t| Some(t.signature.as_str()) != until)
                .take(limit)
                .map(|t| SignatureInfo {
                    signature: t.signature.clone(),
                    block_time: Some(t.at),
                    err: None,
                })
                .collect())
        }

        async fn swap(
            &self,
            signature: &str,
            wallet: Option<&str>,
        ) -> Result<TxSwap, MarketDataError> {
            *self.reads.lock().unwrap() += 1;
            let txs = self.txs.lock().unwrap();
            let Some(tx) = txs.values().flatten().find(|t| t.signature == signature) else {
                return Ok(TxSwap::Missing);
            };
            if wallet.is_some_and(|w| w != tx.wallet) {
                return Ok(TxSwap::NotSwap);
            }
            Ok(TxSwap::Swap(
                tx.wallet.clone(),
                SwapEvent {
                    signature: signature.to_owned(),
                    slot: tx.slot,
                    block_time: Some(tx.at),
                    mint: tx.mint.clone(),
                    side: tx.side,
                    token_amount: 1_000_000,
                    token_decimals: 6,
                    quote: Quote::Sol,
                    quote_amount: tx.lamports,
                    token_after: 0,
                    fee_lamports: 5_000,
                },
            ))
        }
    }

    fn sig(n: usize) -> String {
        format!("{}{n:08}", "B".repeat(80)).replace('0', "z")
    }

    /// `trips` round trips of `wallet`, one every 12 hours up to now, over
    /// 12 mints, each bought for 1 SOL and sold an hour later for 1.2.
    fn trader(chain: &Chain, wallet: &str, trips: usize, first_sig: usize) {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        for k in 0..trips {
            let buy_at = now - 3_600 - (trips - 1 - k) as i64 * 12 * 3_600;
            let mint = format!("mint{}", k % 12);
            for (i, (side, at, lamports)) in [
                (swaps::Side::Buy, buy_at, 1_000_000_000),
                (swaps::Side::Sell, buy_at + 3_600, 1_200_000_000),
            ]
            .into_iter()
            .enumerate()
            {
                let n = first_sig + 2 * k + i;
                chain.add(
                    wallet,
                    Tx {
                        signature: sig(n),
                        wallet: wallet.into(),
                        mint: mint.clone(),
                        side,
                        slot: n as u64,
                        at,
                        lamports,
                    },
                );
            }
        }
    }

    fn env(db: Database, chain: Arc<Chain>) -> ScoreEnv {
        ScoreEnv {
            db,
            source: chain,
            budget: Arc::new(Mutex::new(Budget::new(
                DAILY_RPC_BUDGET,
                OffsetDateTime::now_utc(),
            ))),
            settings: CopySettings {
                wallets: Vec::new(),
                max_polled_wallets: 5,
                gates: GateRules::default(),
            },
            max_position_usd: Decimal::from(25),
            history: HistoryCache::default(),
            pace: StdDuration::ZERO,
            events: None,
        }
    }

    const GOOD: &str = "6pKzXHu1bVW9QY2HzVYtBVAp8fyhv7AjSoq2N3gX2LpQ";
    const THIN: &str = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
    const QUIET: &str = "4Nd1mBQtrMJVYVfKf2PJy9NZUZdTAsp7D4xWLs4gDB4T";

    #[tokio::test]
    async fn history_is_oldest_first_and_later_days_read_only_new_swaps() {
        let chain = Arc::new(Chain::default());
        trader(&chain, GOOD, 10, 1);
        let env = env(Database::init(), chain.clone());
        let now = OffsetDateTime::now_utc();
        let mut calls = Calls::new(&env.budget, env.pace);
        let swaps = history(&env, &mut calls, GOOD, now).await.unwrap().unwrap();
        let slots: Vec<u64> = swaps.iter().map(|s| s.slot).collect();
        assert_eq!(slots, (1..=20).collect::<Vec<u64>>());
        assert_eq!(onchain_copy::round_trips(&swaps).len(), 10);
        assert_eq!(*chain.reads.lock().unwrap(), 20);
        // Next day: two new swaps, only those are read.
        trader(&chain, GOOD, 11, 1);
        let swaps = history(&env, &mut calls, GOOD, now).await.unwrap().unwrap();
        assert_eq!(swaps.len(), 22);
        assert_eq!(*chain.reads.lock().unwrap(), 22);
        // A rate limit stops the run.
        *chain.rate_limited.lock().unwrap() = true;
        assert!(history(&env, &mut calls, GOOD, now).await.is_none());
        assert!(calls.stopped);
        assert!(!calls.take(now).await);
    }

    #[tokio::test]
    async fn scoring_keeps_a_polling_reserve() {
        let chain = Arc::new(Chain::default());
        let env = env(Database::init(), chain);
        let now = OffsetDateTime::now_utc();
        // A fresh day: the run's own cap.
        let mut calls = Calls::new(&env.budget, env.pace);
        let mut taken = 0;
        while calls.take(now).await {
            taken += 1;
        }
        assert_eq!(taken, SCORE_MAX_CALLS);
        // Polling already spent 3,000: scoring stops where the reserve begins.
        let env = super::tests::env(Database::init(), Arc::new(Chain::default()));
        for _ in 0..3_000 {
            env.budget.lock().unwrap().spend(now, true);
        }
        let mut calls = Calls::new(&env.budget, env.pace);
        let mut taken = 0;
        while calls.take(now).await {
            taken += 1;
        }
        assert_eq!(taken, DAILY_RPC_BUDGET - POLL_RESERVE - 3_000);
    }

    async fn connect() -> std::result::Result<Database, Box<dyn std::error::Error>> {
        use surrealdb::{engine::remote::ws::Ws, opt::auth::Root, Surreal};
        let db = Surreal::new::<Ws>(std::env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
        db.signin(Root {
            username: std::env::var("JARVIS_SURREAL_TEST_USER")?,
            password: std::env::var("JARVIS_SURREAL_TEST_PASS")?,
        })
        .await?;
        jarvis_store::testing::use_scratch(
            &db,
            format!("memecoin_score_{}", uuid::Uuid::now_v7().simple()),
            "core",
        )
        .await?;
        jarvis_store::apply_baseline_schema(&db).await?;
        Ok(db)
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn score_all_moves_wallets_by_their_records(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = connect().await?;
        let chain = Arc::new(Chain::default());
        // 24 profitable round trips over 12 days: passes the gates.
        trader(&chain, GOOD, 24, 1);
        // Three round trips: too few.
        trader(&chain, THIN, 3, 1_000);
        for (wallet, source) in [
            (GOOD, WalletSource::Discovered),
            (THIN, WalletSource::Owner),
            (QUIET, WalletSource::Discovered),
        ] {
            store::add_wallet(&db, wallet, source, "test").await?;
        }
        let env = env(db.clone(), chain);
        let now = OffsetDateTime::now_utc();
        let mut calls = Calls::new(&env.budget, env.pace);
        score_all(&env, &mut calls, now).await;
        let wallets = store::list_wallets(&db).await?;
        let good = wallets.iter().find(|w| w.address == GOOD).unwrap();
        assert_eq!(good.status, WalletStatus::Probation);
        assert_eq!(good.stats.round_trips, 24);
        assert!(good.stats.score.is_some_and(|s| s > Decimal::ZERO));
        let thin = wallets.iter().find(|w| w.address == THIN).unwrap();
        assert_eq!(thin.status, WalletStatus::Candidate);
        assert_eq!((thin.stats.round_trips, thin.stats.score), (3, None));
        assert!(thin.stats.scored_at.is_some());
        // Never seen trading: dropped as inactive, so no longer listed.
        assert!(!wallets.iter().any(|w| w.address == QUIET));
        assert_eq!(env.history.lock().unwrap()[GOOD].swaps.len(), 48);
        // A rejected candidate rests a week before it is scored again.
        let used = env.budget.lock().unwrap().used();
        score_all(&env, &mut calls, now).await;
        let thin_calls = env.budget.lock().unwrap().used() - used;
        assert_eq!(thin_calls, 1, "only GOOD's signature list");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn probation_is_passed_only_on_shadows_since_it_began(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        const MINT: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
        let db = connect().await?;
        let chain = Arc::new(Chain::default());
        trader(&chain, GOOD, 24, 1);
        store::add_wallet(&db, GOOD, WalletSource::Discovered, "test").await?;
        store::set_status(&db, GOOD, WalletStatus::Probation, None, "test").await?;
        // Ten profitable shadow copies, all from the day before its
        // probation (re)started.
        let day_ago = OffsetDateTime::now_utc() - time::Duration::days(1);
        for n in 0..10_i64 {
            for (side, price, offset) in [(Side::Buy, "1.00", 0), (Side::Sell, "1.10", 30)] {
                let at = day_ago + time::Duration::minutes(n) + time::Duration::seconds(offset);
                let signal = Signal {
                    id: format!("s{n:02}{offset}"),
                    wallet: GOOD.into(),
                    mint: MINT.into(),
                    side,
                    leader_signature: "5".repeat(87),
                    slot: 300_000_000,
                    leader_at: at - time::Duration::seconds(5),
                    detected_at: at,
                    fill_at: Some(at + time::Duration::seconds(2)),
                    leader_price_usd: d(price),
                    our_price_usd: Some(d(price)),
                    lateness_bps: Some(100),
                    outcome: Outcome::Shadow,
                    strategy_version: 1_000_004,
                };
                store::insert_signal(&db, &signal).await?;
            }
        }
        let env = env(db.clone(), chain);
        let now = OffsetDateTime::now_utc();
        let mut calls = Calls::new(&env.budget, env.pace);
        score_all(&env, &mut calls, now).await;
        let good = store::wallet(&db, GOOD).await?.ok_or("missing")?;
        assert_eq!(
            (good.status, good.stats.shadow_signals),
            (WalletStatus::Probation, 0)
        );
        // The same shadows inside its probation do pass it.
        db.query("UPDATE memecoin_copy_wallets SET changed_at = changed_at - 2d")
            .await?
            .check()?;
        score_all(&env, &mut calls, now).await;
        let good = store::wallet(&db, GOOD).await?.ok_or("missing")?;
        assert_eq!(
            (good.status, good.stats.shadow_signals),
            (WalletStatus::Followed, 10)
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn the_harvest_adds_wallets_that_bought_two_winners(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        const X: &str = "So11111111111111111111111111111111111111112";
        const Y: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
        const Z: &str = "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN";
        const A: &str = "6pKzXHu1bVW9QY2HzVYtBVAp8fyhv7AjSoq2N3gX2LpQ";
        const B: &str = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
        let db = connect().await?;
        let now = OffsetDateTime::now_utc();
        // X and Y doubled in a day, Z rose 10%; all passed the filter.
        for (mint, then, price) in [(X, "1", "2"), (Y, "1", "2"), (Z, "1", "1.1")] {
            for (at, price) in [
                (now - time::Duration::minutes(24 * 60 + 30), then),
                (now - time::Duration::minutes(1), price),
            ] {
                paper_store::record_observation(
                    &db,
                    &paper_store::Observation {
                        mint: mint.into(),
                        at,
                        price_usd: d(price),
                        liquidity_usd: d("100000"),
                        volume_1h_usd: None,
                        buys_1h: None,
                        sells_1h: None,
                    },
                )
                .await?;
            }
            paper_store::insert_candidate(
                &db,
                &paper_store::Candidate {
                    id: uuid::Uuid::now_v7().to_string(),
                    mint: mint.into(),
                    observed_at: now - time::Duration::minutes(1),
                    strategy_version: 1_000_001,
                    reason: None,
                    price_usd: Some(d(price)),
                    liquidity_usd: Some(d("100000")),
                },
            )
            .await?;
        }
        // A bought X and Y, B only X; Z's buyer bought a loser.
        let chain = Arc::new(Chain::default());
        let at = now.unix_timestamp() - 60;
        for (n, (buyer, mint)) in [(A, X), (A, Y), (B, X), (B, Z), (A, Z)]
            .into_iter()
            .enumerate()
        {
            chain.add(
                &format!("pool-{mint}"),
                Tx {
                    signature: sig(n + 1),
                    wallet: buyer.into(),
                    mint: mint.into(),
                    side: swaps::Side::Buy,
                    slot: n as u64,
                    at,
                    lamports: 1_000_000_000,
                },
            );
        }
        let env = env(db.clone(), chain);
        let mut calls = Calls::new(&env.budget, env.pace);
        harvest(&env, &mut calls, now).await;
        let wallets = store::list_wallets(&db).await?;
        let added: Vec<(&str, WalletSource)> = wallets
            .iter()
            .map(|w| (w.address.as_str(), w.source))
            .collect();
        assert_eq!(added, [(A, WalletSource::Discovered)]);
        Ok(())
    }

    fn d(value: &str) -> Decimal {
        Decimal::from_str(value).unwrap()
    }

    fn scored(address: &str, status: WalletStatus, score: Option<i64>) -> Scored {
        Scored {
            address: address.into(),
            status,
            score: score.map(Decimal::from).ok_or(Reject::SampleTooSmall),
            changed_at: OffsetDateTime::now_utc(),
            copies: Vec::new(),
            leader_trips: Vec::new(),
            shadows: Vec::new(),
            swaps: Vec::new(),
            last_swap_at: Some(OffsetDateTime::now_utc()),
        }
    }

    fn shadow(ret: i64, late: i64) -> ShadowSignal {
        ShadowSignal {
            copy_return_bps: ret,
            lateness_bps: late,
        }
    }

    #[test]
    fn decisions_follow_the_gates_probation_and_free_slots() {
        let now = OffsetDateTime::now_utc();
        let gates = GateRules::default();
        let mut wallets = vec![
            // Passing candidates: the best two fill the two free slots.
            scored("c1", WalletStatus::Candidate, Some(100)),
            scored("c2", WalletStatus::Candidate, Some(300)),
            scored("c3", WalletStatus::Candidate, Some(200)),
            // Failing the gates: stays a candidate, or goes back to one.
            scored("c4", WalletStatus::Candidate, None),
            scored("f1", WalletStatus::Followed, None),
            // Probation with enough good shadow copies: followed.
            scored("p1", WalletStatus::Probation, Some(50)),
            // Probation with bad ones: back to candidate.
            scored("p2", WalletStatus::Probation, Some(50)),
            // Probation still waiting.
            scored("p3", WalletStatus::Probation, Some(50)),
        ];
        wallets[5].shadows = (0..10).map(|_| shadow(200, 300)).collect();
        wallets[6].shadows = (0..10).map(|_| shadow(-200, 300)).collect();
        wallets[7].shadows = vec![shadow(200, 300)];
        let changes = decide(&wallets, 0, 4, d("25"), gates, now);
        let to = |a: &str| {
            changes
                .iter()
                .find(|(w, _, _)| w == a)
                .map(|(_, status, reason)| (*status, *reason))
        };
        assert_eq!(to("f1"), Some((WalletStatus::Candidate, None)));
        assert_eq!(to("p1"), Some((WalletStatus::Followed, None)));
        assert_eq!(to("p2"), Some((WalletStatus::Candidate, None)));
        assert_eq!(to("p3"), None);
        // p1 and p3 hold two of four slots.
        assert_eq!(to("c2"), Some((WalletStatus::Probation, None)));
        assert_eq!(to("c3"), Some((WalletStatus::Probation, None)));
        assert_eq!(to("c1"), None);
        assert_eq!(to("c4"), None);
        // Two followed wallets left unscored keep their slots: no room.
        let changes = decide(&wallets, 2, 4, d("25"), gates, now);
        assert!(!changes
            .iter()
            .any(|(_, status, _)| *status == WalletStatus::Probation));
    }

    #[test]
    fn drop_rules_inactivity_and_clusters_drop_wallets() {
        let now = OffsetDateTime::now_utc();
        let mut wallets = vec![
            scored("f1", WalletStatus::Followed, Some(100)),
            scored("f2", WalletStatus::Followed, Some(50)),
            scored("c1", WalletStatus::Candidate, Some(10)),
            scored("f3", WalletStatus::Followed, Some(10)),
        ];
        // f1 and f2 bought the same mints in the same slots: f2 goes.
        let buy = |slot| Swap {
            mint: "m".into(),
            side: Side::Buy,
            slot,
            at: now,
            token_amount: 1,
            lamports: 1,
            fee_lamports: 0,
        };
        let same: Vec<Swap> = (1..=3).map(buy).collect();
        wallets[0].swaps = same.clone();
        wallets[1].swaps = same;
        // A candidate quiet for a month is dropped.
        wallets[2].last_swap_at = Some(now - time::Duration::days(31));
        // Five losing copies in a row drop a followed wallet.
        wallets[3].copies = (0..5)
            .map(|i| CopyTrade {
                mint: format!("m{i}"),
                filled_at: now,
                net_pnl_usd: d("-1"),
                rug_exit: false,
                leader_sold_at: None,
            })
            .collect();
        let changes = decide(&wallets, 0, 5, d("25"), GateRules::default(), now);
        assert!(changes.contains(&(
            "f2".into(),
            WalletStatus::Dropped,
            Some(DropReason::Clustered)
        )));
        assert!(changes.contains(&(
            "c1".into(),
            WalletStatus::Dropped,
            Some(DropReason::Inactive)
        )));
        assert!(changes.contains(&(
            "f3".into(),
            WalletStatus::Dropped,
            Some(DropReason::LosingStreak)
        )));
        assert!(!changes.iter().any(|(w, _, _)| w == "f1"));
    }

    fn row(side: Side, outcome: Outcome, price: Option<&str>, late: Option<i64>) -> Signal {
        let now = OffsetDateTime::now_utc();
        Signal {
            id: uuid::Uuid::now_v7().to_string(),
            wallet: "w".into(),
            mint: "m".into(),
            side,
            leader_signature: "s".into(),
            slot: 1,
            leader_at: now,
            detected_at: now,
            fill_at: None,
            leader_price_usd: d("1"),
            our_price_usd: price.map(d),
            lateness_bps: late,
            outcome,
            strategy_version: 1,
        }
    }

    #[test]
    fn shadow_returns_pair_each_buy_with_the_next_sale() {
        let signals = vec![
            row(Side::Buy, Outcome::Shadow, Some("1.00"), Some(400)),
            row(Side::Buy, Outcome::Skipped(SkipReason::Stale), None, None),
            row(Side::Sell, Outcome::Shadow, Some("1.10"), Some(100)),
            // Still open: not counted.
            row(Side::Buy, Outcome::Shadow, Some("2"), Some(50)),
        ];
        assert_eq!(shadow_signals(&signals, None), [shadow(1_000, 400)]);
    }

    #[test]
    fn probation_counts_only_the_shadows_since_it_began() {
        let mut signals = vec![
            row(Side::Buy, Outcome::Shadow, Some("1.00"), Some(400)),
            row(Side::Sell, Outcome::Shadow, Some("1.10"), Some(100)),
            row(Side::Buy, Outcome::Shadow, Some("1.00"), Some(300)),
            row(Side::Sell, Outcome::Shadow, Some("0.90"), Some(100)),
        ];
        let started = signals[2].detected_at;
        for old in &mut signals[..2] {
            old.detected_at = started - time::Duration::days(3);
        }
        assert_eq!(shadow_signals(&signals, None).len(), 2);
        assert_eq!(
            shadow_signals(&signals, Some(started)),
            [shadow(-1_000, 300)]
        );
        // An enable just now: nothing counts yet.
        let now = started + time::Duration::seconds(1);
        assert!(shadow_signals(&signals, Some(now)).is_empty());
    }

    #[test]
    fn copy_results_track_drawdown_and_the_current_streak() {
        let now = OffsetDateTime::now_utc();
        let copy = |net: &str| CopyTrade {
            mint: "m".into(),
            filled_at: now,
            net_pnl_usd: d(net),
            rug_exit: false,
            leader_sold_at: None,
        };
        let copies = [copy("5"), copy("-3"), copy("-4"), copy("2"), copy("-1")];
        assert_eq!(copy_results(&copies), (d("-1"), d("7"), 1));
        assert_eq!(median(vec![3, 1, 2]), Some(2));
        assert_eq!(median(vec![]), None);
    }
}
