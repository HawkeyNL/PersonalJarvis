//! The daily copy-wallet scoring: add the owner's seed wallets, harvest
//! candidates from recent winners, rescore every wallet through the gates
//! of [`jarvis_onchain::copy`], and move wallets along candidate, probation,
//! followed and dropped. It shares the follower's RPC budget, and uses at
//! most [`SCORE_MAX_CALLS`] of it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use jarvis_onchain::copy::{
    self as onchain_copy, CopyTrade, DropReason, FollowRecord, History, Launch, Probation, Ranked,
    ShadowSignal, Side, Swap, WalletSource, WalletStatus,
};
use jarvis_onchain::profile::CopySettings;
use jarvis_onchain::signals::{self, Series, SignalId};
use jarvis_store::Database;
use rust_decimal::Decimal;
use time::OffsetDateTime;

use super::follower::{spend, SharedBudget};
use super::scored_swap;
use super::store::{self, Outcome, Signal, Wallet, WalletStats};
use crate::memecoin::store::{self as paper_store, Trip};
use crate::memecoin::{bounded, fetch_pairs, is_mint, main_pair, MarketSource, TickStats};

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
/// Transactions read per scored wallet, the newest first.
pub const SCORE_TXS: usize = 100;
/// RPC calls a day's scoring and harvest use at most.
pub const SCORE_MAX_CALLS: u32 = 5_000;
const CALL_TIMEOUT: StdDuration = StdDuration::from_secs(10);
/// Pages of candidate decisions read for the harvest.
const CANDIDATE_PAGES: usize = 10;
const CHANGED_BY: &str = "copy-score";

pub(super) struct ScoreEnv {
    pub db: Database,
    pub source: Arc<dyn MarketSource>,
    pub budget: SharedBudget,
    pub settings: CopySettings,
    pub max_position_usd: Decimal,
}

/// RPC calls this run may still make.
struct Calls<'a> {
    budget: &'a SharedBudget,
    used: u32,
}

impl Calls<'_> {
    fn take(&mut self, now: OffsetDateTime) -> bool {
        if self.used >= SCORE_MAX_CALLS || !spend(self.budget, now, false) {
            return false;
        }
        self.used += 1;
        true
    }
}

/// One day's run. Each step is best effort: what fails is logged and
/// skipped, and nothing changes for a wallet that could not be read.
pub(super) async fn daily(env: ScoreEnv) {
    let now = OffsetDateTime::now_utc();
    let mut calls = Calls {
        budget: &env.budget,
        used: 0,
    };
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
        if !calls.take(now) {
            break;
        }
        let signatures = env.source.signatures(&pool, None, HARVEST_TXS);
        let Ok(Ok(signatures)) = tokio::time::timeout(CALL_TIMEOUT, signatures).await else {
            continue;
        };
        for info in signatures.iter().filter(|s| s.err.is_none()) {
            if !calls.take(now) {
                break 'mints;
            }
            let swap = env.source.swap(&info.signature, None);
            if let Ok(Ok(Some((wallet, event)))) = tokio::time::timeout(CALL_TIMEOUT, swap).await {
                if event.mint == mint && event.side == jarvis_market_data::swaps::Side::Buy {
                    bought.entry(wallet).or_default().insert(mint);
                }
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

/// The wallet's swaps over its newest [`SCORE_TXS`] transactions. `None`
/// when the budget ran out, `Some(Err)` when the provider failed.
async fn history(
    env: &ScoreEnv,
    calls: &mut Calls<'_>,
    address: &str,
    now: OffsetDateTime,
) -> Option<Result<Vec<Swap>, ()>> {
    if !calls.take(now) {
        return None;
    }
    let signatures = env.source.signatures(address, None, SCORE_TXS);
    let Ok(Ok(signatures)) = tokio::time::timeout(CALL_TIMEOUT, signatures).await else {
        return Some(Err(()));
    };
    let since = (now - onchain_copy::WINDOW).unix_timestamp();
    let mut swaps = Vec::new();
    for info in signatures
        .iter()
        .filter(|s| s.err.is_none() && s.block_time.is_some_and(|at| at > since))
    {
        if !calls.take(now) {
            return None;
        }
        let swap = env.source.swap(&info.signature, Some(address));
        match tokio::time::timeout(CALL_TIMEOUT, swap).await {
            Ok(Ok(Some((_, event)))) => swaps.extend(scored_swap(&event)),
            Ok(Ok(None)) => {}
            _ => return Some(Err(())),
        }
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
fn copy_trades(signals: &[Signal], trips: &HashMap<&str, &Trip>) -> Vec<CopyTrade> {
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

/// Each shadow buy closed by a later shadow sale of the same mint, as the
/// return copying it would have made and its lateness.
fn shadow_signals(signals: &[Signal]) -> Vec<ShadowSignal> {
    let shadows: Vec<&Signal> = signals
        .iter()
        .filter(|s| s.outcome == Outcome::Shadow)
        .collect();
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
    let mut order: Vec<&Wallet> = wallets
        .iter()
        .filter(|w| w.status != WalletStatus::Dropped && !w.disabled_by_owner)
        .collect();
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
                // ponytail: creators and plain transfers in are not read yet,
                // so the insider gate sees none; read mint creators to add it.
                created: &BTreeSet::new(),
                transfers_in: &[],
            },
            env.settings.gates,
            now,
        );
        let since = now - onchain_copy::WINDOW;
        let signals =
            store::list_signals(&env.db, Some(&wallet.address), since, store::MAX_SIGNALS);
        let Ok(signals) = bounded("copy signals", signals).await else {
            continue;
        };
        let copies = copy_trades(&signals, &trips);
        let shadows = shadow_signals(&signals);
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
                .filter(|s| s.side == Side::Buy && s.outcome == Outcome::Shadow)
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
        let upsert =
            store::upsert_wallet(&env.db, &wallet.address, wallet.source, &stats, CHANGED_BY);
        let _ = bounded("copy wallet", upsert).await;
        scored.push(Scored {
            address: wallet.address.clone(),
            status: wallet.status,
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
        env.settings.gates,
        now,
    );
    for (address, status, reason) in changes {
        tracing::info!(
            status = status.as_str(),
            reason = reason.map(DropReason::as_str),
            "memecoin copy: wallet moved"
        );
        let set = store::set_status(&env.db, &address, status, reason, CHANGED_BY);
        let _ = bounded("copy wallet", set).await;
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use jarvis_onchain::copy::{GateRules, Reject};

    use super::super::store::SkipReason;
    use super::*;

    fn d(value: &str) -> Decimal {
        Decimal::from_str(value).unwrap()
    }

    fn scored(address: &str, status: WalletStatus, score: Option<i64>) -> Scored {
        Scored {
            address: address.into(),
            status,
            score: score.map(Decimal::from).ok_or(Reject::SampleTooSmall),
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
        assert_eq!(shadow_signals(&signals), [shadow(1_000, 400)]);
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
