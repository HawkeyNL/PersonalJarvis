//! Copy wallets and copy signals (schema 0026).
//!
//! Paper only: a wallet row is what the scoring found, a signal row is what
//! the paper trader did with one of a wallet's swaps. Neither is an order.
//! Values are checked or clamped to the schema bounds here, so a write never
//! fails on an assertion.

use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;

use jarvis_onchain::copy::{DropReason, Side, WalletSource, WalletStatus};
use jarvis_store::Database;

use super::super::store::{
    decimal, record_rows, rfc3339, rows, run, valid_address, MemecoinStoreError, Result,
};

/// Copy signals are kept this long.
pub const SIGNAL_RETENTION_DAYS: u32 = 90;
/// The most wallets listed: owner seeds, candidates and the polled wallets
/// fit.
pub const MAX_WALLETS: usize = 200;
/// The most signal rows a listing returns.
pub const MAX_SIGNALS: usize = 1_000;

const MAX_COUNT: u64 = 1_000_000;
const MAX_ACTIVE_DAYS: u64 = 366;
const MAX_HOLD_SECS: i64 = 100_000_000;
const MIN_BPS: i64 = jarvis_onchain::copy::MIN_STORED_BPS;
const MAX_BPS: i64 = jarvis_onchain::copy::MAX_STORED_BPS;
const MAX_CHANGED_BY: usize = 64;
/// The schema's decimal strings have at most 20 integer digits.
const MAX_DECIMAL: Decimal = Decimal::from_parts(0x630F_FFFF, 0x6BC7_5E2D, 0x5, false, 0);

/// What the scoring found for a wallet over its window. Leader numbers come
/// from its own round trips; `net_pnl_usd`, `max_drawdown_usd`,
/// `losing_streak` and `median_lateness_bps` are our paper copies of it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WalletStats {
    pub score: Option<Decimal>,
    pub round_trips: u64,
    pub mints: u64,
    pub active_days: u64,
    pub losing_streak: u64,
    pub shadow_signals: u64,
    pub median_hold_secs: Option<i64>,
    pub median_return_bps: Option<i64>,
    pub median_lateness_bps: Option<i64>,
    pub net_pnl_usd: Option<Decimal>,
    pub max_drawdown_usd: Option<Decimal>,
    pub profit_factor: Option<Decimal>,
    pub last_trade_at: Option<OffsetDateTime>,
    pub scored_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wallet {
    pub address: String,
    pub source: WalletSource,
    pub status: WalletStatus,
    /// Set by the owner; only the owner clears it.
    pub disabled_by_owner: bool,
    /// Exactly a dropped wallet has one.
    pub drop_reason: Option<DropReason>,
    pub stats: WalletStats,
    pub changed_at: OffsetDateTime,
    pub changed_by: String,
}

/// Why a signal was not followed (0026 `skip_reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Our quote was more than the strategy's `max_chase_bps` above the
    /// leader's price.
    PriceRan,
    /// The leader's swap was older than `max_signal_age_secs` when seen.
    Stale,
    /// The leader sold before our delayed fill.
    LeaderAlreadyOut,
    /// The leader's buy was below `min_leader_buy_lamports`.
    SmallLeader,
    /// The paper trader's queue was full.
    QueueFull,
    /// The hard filter or the rug checks rejected the mint.
    Filter,
    /// A slot, strategy, mint, daily or risk limit.
    Caps,
    /// The paper trader is paused.
    Paused,
    /// The copy strategy or the wallet is disabled.
    Disabled,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PriceRan => "price_ran",
            Self::Stale => "stale",
            Self::LeaderAlreadyOut => "leader_already_out",
            Self::SmallLeader => "small_leader",
            Self::QueueFull => "queue_full",
            Self::Filter => "filter",
            Self::Caps => "caps",
            Self::Paused => "paused",
            Self::Disabled => "disabled",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        [
            Self::PriceRan,
            Self::Stale,
            Self::LeaderAlreadyOut,
            Self::SmallLeader,
            Self::QueueFull,
            Self::Filter,
            Self::Caps,
            Self::Paused,
            Self::Disabled,
        ]
        .into_iter()
        .find(|reason| reason.as_str() == value)
        .ok_or(MemecoinStoreError::InvalidData)
    }
}

/// What paper did with a signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A buy opened this paper trip, or a sell closed it (`leader_exit`).
    Entered {
        trip_id: String,
    },
    /// A probation wallet's swap, quoted but not traded.
    Shadow,
    Skipped(SkipReason),
}

/// One swap of a copy wallet and what paper did with it.
#[derive(Debug, Clone, PartialEq)]
pub struct Signal {
    pub id: String,
    pub wallet: String,
    pub mint: String,
    pub side: Side,
    pub leader_signature: String,
    pub slot: u64,
    pub leader_at: OffsetDateTime,
    pub detected_at: OffsetDateTime,
    /// When our fill was quoted; `None` when nothing was quoted.
    pub fill_at: Option<OffsetDateTime>,
    pub leader_price_usd: Decimal,
    pub our_price_usd: Option<Decimal>,
    /// Our price against the leader's; clamped to the schema bounds.
    pub lateness_bps: Option<i64>,
    pub outcome: Outcome,
    pub strategy_version: u32,
}

fn wallet_status(value: &str) -> Result<WalletStatus> {
    [
        WalletStatus::Candidate,
        WalletStatus::Probation,
        WalletStatus::Followed,
        WalletStatus::Dropped,
    ]
    .into_iter()
    .find(|status| status.as_str() == value)
    .ok_or(MemecoinStoreError::InvalidData)
}

fn drop_reason(value: &str) -> Result<DropReason> {
    [
        DropReason::Drawdown,
        DropReason::LosingStreak,
        DropReason::RugExposure,
        DropReason::FrontRunsCopiers,
        DropReason::TooFast,
        DropReason::Inactive,
        DropReason::Clustered,
        DropReason::ClaudeReview,
    ]
    .into_iter()
    .find(|reason| reason.as_str() == value)
    .ok_or(MemecoinStoreError::InvalidData)
}

fn wallet_source(value: &str) -> Result<WalletSource> {
    [WalletSource::Owner, WalletSource::Discovered]
        .into_iter()
        .find(|source| source.as_str() == value)
        .ok_or(MemecoinStoreError::InvalidData)
}

fn side_str(side: Side) -> &'static str {
    match side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

fn valid_changed_by(changed_by: &str) -> bool {
    (1..=MAX_CHANGED_BY).contains(&changed_by.chars().count())
}

/// A transaction signature as the schema checks it.
fn valid_signature(signature: &str) -> bool {
    (64..=88).contains(&signature.len())
        && signature
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() && !b"0OIl".contains(&b))
}

/// `value` within the schema's decimal range, as its string.
fn bounded_decimal(value: Decimal, non_negative: bool) -> String {
    let min = if non_negative {
        Decimal::ZERO
    } else {
        -MAX_DECIMAL
    };
    value.clamp(min, MAX_DECIMAL).normalize().to_string()
}

/// `<datetime>$name` for a value, `NONE` without one.
fn datetime_or_none(value: Option<OffsetDateTime>, name: &str) -> String {
    match value {
        Some(_) => format!("<datetime>${name}"),
        None => "NONE".to_owned(),
    }
}

fn bps(value: i64) -> i64 {
    value.clamp(MIN_BPS, MAX_BPS)
}

/// Add `address` as a candidate from `source`, unless it is listed already.
/// `true` when it was added.
pub async fn add_wallet(
    db: &Database,
    address: &str,
    source: WalletSource,
    changed_by: &str,
) -> Result<bool> {
    if !valid_address(address) || !valid_changed_by(changed_by) {
        return Err(MemecoinStoreError::InvalidData);
    }
    let existing: Vec<String> = record_rows(
        db,
        "SELECT VALUE record::id(id) FROM $rid",
        "memecoin_copy_wallets",
        address,
        json!({}),
    )
    .await?;
    if !existing.is_empty() {
        return Ok(false);
    }
    run(
        db,
        "CREATE memecoin_copy_wallets SET id = $id, source = $source, status = 'candidate', \
         disabled_by_owner = false, drop_reason = NONE, round_trips = 0, mints = 0, \
         active_days = 0, losing_streak = 0, shadow_signals = 0, changed_at = time::now(), \
         changed_by = $changed_by RETURN NONE",
        json!({"id": address, "source": source.as_str(), "changed_by": changed_by}),
    )
    .await?;
    Ok(true)
}

/// A wallet as a slow reader (the daily scoring) saw it. A write guarded by
/// it applies only while the wallet is unchanged since: same status, same
/// `changed_at`, not disabled. So an owner disable or enable, or Claude's
/// drop or pause, made meanwhile is never undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub status: WalletStatus,
    pub changed_at: OffsetDateTime,
}

impl Wallet {
    pub fn seen(&self) -> Seen {
        Seen {
            status: self.status,
            changed_at: self.changed_at,
        }
    }
}

const SEEN_GUARD: &str = " WHERE status = $seen_status AND changed_at = <datetime>$seen_at \
     AND disabled_by_owner = false";

/// Adds the [`Seen`] guard's parameters to `params`.
fn guarded(mut params: serde_json::Value, seen: Option<Seen>) -> Result<serde_json::Value> {
    if let Some(seen) = seen {
        params["seen_status"] = seen.status.as_str().into();
        params["seen_at"] = rfc3339(seen.changed_at)?.into();
    }
    Ok(params)
}

const STATS_SET: &str = "score = $score, round_trips = $round_trips, mints = $mints, \
     active_days = $active_days, losing_streak = $losing_streak, \
     shadow_signals = $shadow_signals, median_hold_secs = $median_hold_secs, \
     median_return_bps = $median_return_bps, median_lateness_bps = $median_lateness_bps, \
     net_pnl_usd = $net_pnl_usd, max_drawdown_usd = $max_drawdown_usd, \
     profit_factor = $profit_factor";

/// `stats` as the parameters of [`STATS_SET`] and the two datetimes,
/// clamped to the schema bounds, and the datetimes' SET clause.
fn stats_params(stats: &WalletStats) -> Result<(serde_json::Value, String)> {
    let count = |value: u64| value.min(MAX_COUNT);
    let params = json!({
        "score": stats.score.map(|v| bounded_decimal(v, false)),
        "round_trips": count(stats.round_trips),
        "mints": count(stats.mints),
        "active_days": stats.active_days.min(MAX_ACTIVE_DAYS),
        "losing_streak": count(stats.losing_streak),
        "shadow_signals": count(stats.shadow_signals),
        "median_hold_secs": stats.median_hold_secs.map(|v| v.clamp(0, MAX_HOLD_SECS)),
        "median_return_bps": stats.median_return_bps.map(bps),
        "median_lateness_bps": stats.median_lateness_bps.map(bps),
        "net_pnl_usd": stats.net_pnl_usd.map(|v| bounded_decimal(v, false)),
        "max_drawdown_usd": stats.max_drawdown_usd.map(|v| bounded_decimal(v, true)),
        "profit_factor": stats.profit_factor.map(|v| bounded_decimal(v, true)),
        "last_trade_at": stats.last_trade_at.map(rfc3339).transpose()?,
        "scored_at": stats.scored_at.map(rfc3339).transpose()?,
    });
    let times = format!(
        "last_trade_at = {}, scored_at = {}",
        datetime_or_none(stats.last_trade_at, "last_trade_at"),
        datetime_or_none(stats.scored_at, "scored_at"),
    );
    Ok((params, times))
}

/// Record `stats` for `address`, adding it as a candidate from `source` when
/// it is not listed. Numbers are clamped to the schema bounds. Its status,
/// source and owner flag are left as they are. Unguarded: the scoring uses
/// [`record_stats`].
pub async fn upsert_wallet(
    db: &Database,
    address: &str,
    source: WalletSource,
    stats: &WalletStats,
    changed_by: &str,
) -> Result<()> {
    if !valid_address(address) || !valid_changed_by(changed_by) {
        return Err(MemecoinStoreError::InvalidData);
    }
    let (mut params, times) = stats_params(stats)?;
    params["id"] = address.into();
    params["source"] = source.as_str().into();
    params["changed_by"] = changed_by.into();
    record_rows::<serde::de::IgnoredAny>(
        db,
        &format!(
            "UPSERT $rid SET id = $id, \
         source = IF source = NONE THEN $source ELSE source END, \
         status = IF status = NONE THEN 'candidate' ELSE status END, \
         disabled_by_owner = IF disabled_by_owner = NONE THEN false ELSE disabled_by_owner END, \
         {STATS_SET}, {times}, \
         changed_at = IF changed_at = NONE THEN time::now() ELSE changed_at END, \
         changed_by = IF changed_by = NONE THEN $changed_by ELSE changed_by END \
         RETURN NONE"
        ),
        "memecoin_copy_wallets",
        address,
        params,
    )
    .await?;
    Ok(())
}

/// Record the scoring's `stats` for a listed wallet, only while it is as
/// `seen`. `false` when it changed meanwhile (or is gone): nothing is
/// written.
pub async fn record_stats(
    db: &Database,
    address: &str,
    stats: &WalletStats,
    seen: Seen,
) -> Result<bool> {
    let (params, times) = stats_params(stats)?;
    let changed: Vec<String> = record_rows(
        db,
        &format!("UPDATE $rid SET {STATS_SET}, {times}{SEEN_GUARD} RETURN VALUE record::id(id)"),
        "memecoin_copy_wallets",
        address,
        guarded(params, Some(seen))?,
    )
    .await?;
    Ok(changed.len() == 1)
}

/// Move `address` to `status`; a drop needs its reason and nothing else may
/// have one. `false` when there is no such wallet.
pub async fn set_status(
    db: &Database,
    address: &str,
    status: WalletStatus,
    reason: Option<DropReason>,
    changed_by: &str,
) -> Result<bool> {
    move_wallet(db, address, status, reason, changed_by, None).await
}

/// [`set_status`] for the scoring: only while the wallet is as `seen`.
/// `false` when it changed meanwhile (or is gone).
pub async fn set_status_seen(
    db: &Database,
    address: &str,
    status: WalletStatus,
    reason: Option<DropReason>,
    changed_by: &str,
    seen: Seen,
) -> Result<bool> {
    move_wallet(db, address, status, reason, changed_by, Some(seen)).await
}

async fn move_wallet(
    db: &Database,
    address: &str,
    status: WalletStatus,
    reason: Option<DropReason>,
    changed_by: &str,
    seen: Option<Seen>,
) -> Result<bool> {
    if !valid_changed_by(changed_by) || (status == WalletStatus::Dropped) != reason.is_some() {
        return Err(MemecoinStoreError::InvalidData);
    }
    let guard = if seen.is_some() { SEEN_GUARD } else { "" };
    let params = json!({
        "status": status.as_str(),
        "reason": reason.map(DropReason::as_str),
        "changed_by": changed_by,
    });
    let changed: Vec<String> = record_rows(
        db,
        &format!(
            "UPDATE $rid SET status = $status, drop_reason = $reason, changed_at = time::now(), \
             changed_by = $changed_by{guard} RETURN VALUE record::id(id)"
        ),
        "memecoin_copy_wallets",
        address,
        guarded(params, seen)?,
    )
    .await?;
    Ok(changed.len() == 1)
}

/// The owner's disable or enable of `address`. `false` when there is no
/// such wallet.
pub async fn set_owner_disabled(
    db: &Database,
    address: &str,
    disabled: bool,
    changed_by: &str,
) -> Result<bool> {
    if !valid_address(address) || !valid_changed_by(changed_by) {
        return Err(MemecoinStoreError::InvalidData);
    }
    let changed: Vec<String> = record_rows(
        db,
        "UPDATE $rid SET disabled_by_owner = $disabled, changed_at = time::now(), \
         changed_by = $changed_by RETURN VALUE record::id(id)",
        "memecoin_copy_wallets",
        address,
        json!({"disabled": disabled, "changed_by": changed_by}),
    )
    .await?;
    Ok(changed.len() == 1)
}

/// The owner's enable of `address`: clears the owner's flag, and a followed
/// or probation wallet starts probation over, shadow only with its shadow
/// count reset (the scoring counts a probation wallet's shadows from its
/// `changed_at`). Any other status stays. `false` when there is no such
/// wallet.
pub async fn owner_enable(db: &Database, address: &str, changed_by: &str) -> Result<bool> {
    if !valid_address(address) || !valid_changed_by(changed_by) {
        return Err(MemecoinStoreError::InvalidData);
    }
    let changed: Vec<String> = record_rows(
        db,
        "UPDATE $rid SET disabled_by_owner = false, \
         shadow_signals = IF status IN ['followed', 'probation'] THEN 0 ELSE shadow_signals END, \
         status = IF status = 'followed' THEN 'probation' ELSE status END, \
         changed_at = time::now(), changed_by = $changed_by RETURN VALUE record::id(id)",
        "memecoin_copy_wallets",
        address,
        json!({"changed_by": changed_by}),
    )
    .await?;
    Ok(changed.len() == 1)
}

/// Remove `address` if it is a discovered candidate, only while it is as
/// `seen` (so never once the owner disabled it). `true` when removed.
pub async fn remove_candidate(db: &Database, address: &str, seen: Seen) -> Result<bool> {
    let removed: Vec<serde::de::IgnoredAny> = record_rows(
        db,
        &format!(
            "DELETE $rid{SEEN_GUARD} AND status = 'candidate' AND source = 'discovered' \
             RETURN BEFORE"
        ),
        "memecoin_copy_wallets",
        address,
        guarded(json!({}), Some(seen))?,
    )
    .await?;
    Ok(removed.len() == 1)
}

#[derive(Deserialize)]
struct WalletRow {
    id: String,
    source: String,
    status: String,
    disabled_by_owner: bool,
    drop_reason: Option<String>,
    score: Option<String>,
    round_trips: u64,
    mints: u64,
    active_days: u64,
    losing_streak: u64,
    shadow_signals: u64,
    median_hold_secs: Option<i64>,
    median_return_bps: Option<i64>,
    median_lateness_bps: Option<i64>,
    net_pnl_usd: Option<String>,
    max_drawdown_usd: Option<String>,
    profit_factor: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    last_trade_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    scored_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    changed_at: OffsetDateTime,
    changed_by: String,
}

impl TryFrom<WalletRow> for Wallet {
    type Error = MemecoinStoreError;

    fn try_from(row: WalletRow) -> Result<Self> {
        let optional = |value: Option<String>| value.as_deref().map(decimal).transpose();
        Ok(Self {
            source: wallet_source(&row.source)?,
            status: wallet_status(&row.status)?,
            disabled_by_owner: row.disabled_by_owner,
            drop_reason: row.drop_reason.as_deref().map(drop_reason).transpose()?,
            stats: WalletStats {
                score: optional(row.score)?,
                round_trips: row.round_trips,
                mints: row.mints,
                active_days: row.active_days,
                losing_streak: row.losing_streak,
                shadow_signals: row.shadow_signals,
                median_hold_secs: row.median_hold_secs,
                median_return_bps: row.median_return_bps,
                median_lateness_bps: row.median_lateness_bps,
                net_pnl_usd: optional(row.net_pnl_usd)?,
                max_drawdown_usd: optional(row.max_drawdown_usd)?,
                profit_factor: optional(row.profit_factor)?,
                last_trade_at: row.last_trade_at,
                scored_at: row.scored_at,
            },
            address: row.id,
            changed_at: row.changed_at,
            changed_by: row.changed_by,
        })
    }
}

const WALLET_FIELDS: &str = "record::id(id) AS id, source, status, disabled_by_owner, \
     drop_reason, score, round_trips, mints, active_days, losing_streak, shadow_signals, \
     median_hold_secs, median_return_bps, median_lateness_bps, net_pnl_usd, max_drawdown_usd, \
     profit_factor, last_trade_at, scored_at, changed_at, changed_by";

/// Every wallet that is not dropped, by address, at most [`MAX_WALLETS`].
/// Dropped wallets stay stored, so they are never added again.
pub async fn list_wallets(db: &Database) -> Result<Vec<Wallet>> {
    let rows: Vec<WalletRow> = rows(
        db,
        &format!(
            "SELECT {WALLET_FIELDS} FROM memecoin_copy_wallets \
             WHERE status != 'dropped' ORDER BY id LIMIT $limit"
        ),
        json!({"limit": MAX_WALLETS}),
    )
    .await?;
    rows.into_iter().map(Wallet::try_from).collect()
}

/// The most recently changed dropped wallets, newest first, at most `limit`
/// (capped at [`MAX_WALLETS`]).
pub async fn list_dropped(db: &Database, limit: usize) -> Result<Vec<Wallet>> {
    let rows: Vec<WalletRow> = rows(
        db,
        &format!(
            "SELECT {WALLET_FIELDS} FROM memecoin_copy_wallets \
             WHERE status = 'dropped' ORDER BY changed_at DESC, id LIMIT $limit"
        ),
        json!({"limit": limit.min(MAX_WALLETS)}),
    )
    .await?;
    rows.into_iter().map(Wallet::try_from).collect()
}

/// The wallet at `address`, dropped or not.
pub async fn wallet(db: &Database, address: &str) -> Result<Option<Wallet>> {
    if !valid_address(address) {
        return Err(MemecoinStoreError::InvalidData);
    }
    let rows: Vec<WalletRow> = record_rows(
        db,
        &format!("SELECT {WALLET_FIELDS} FROM $rid"),
        "memecoin_copy_wallets",
        address,
        json!({}),
    )
    .await?;
    rows.into_iter().next().map(Wallet::try_from).transpose()
}

pub async fn insert_signal(db: &Database, signal: &Signal) -> Result<()> {
    let (trip_id, skip_reason, outcome) = match &signal.outcome {
        Outcome::Entered { trip_id } => (Some(trip_id.as_str()), None, "entered"),
        Outcome::Shadow => (None, None, "shadow"),
        Outcome::Skipped(reason) => (None, Some(reason.as_str()), "skipped"),
    };
    let valid = !signal.id.is_empty()
        && signal.id.len() <= 64
        && valid_address(&signal.wallet)
        && valid_address(&signal.mint)
        && valid_signature(&signal.leader_signature)
        && i64::try_from(signal.slot).is_ok()
        && signal.strategy_version >= 1
        && trip_id.is_none_or(|id| (1..=64).contains(&id.len()))
        && signal.leader_price_usd >= Decimal::ZERO
        && signal.our_price_usd.is_none_or(|p| p >= Decimal::ZERO);
    if !valid {
        return Err(MemecoinStoreError::InvalidData);
    }
    run(
        db,
        &format!(
        "CREATE memecoin_copy_signals SET id = $id, wallet = $wallet, mint = $mint, side = $side, \
         leader_signature = $leader_signature, slot = $slot, \
         leader_at = <datetime>$leader_at, detected_at = <datetime>$detected_at, \
         fill_at = {fill_at}, \
         leader_price_usd = $leader_price_usd, our_price_usd = $our_price_usd, \
         lateness_bps = $lateness_bps, outcome = $outcome, skip_reason = $skip_reason, \
         trip_id = $trip_id, strategy_version = $strategy_version RETURN NONE",
            fill_at = datetime_or_none(signal.fill_at, "fill_at"),
        ),
        json!({
            "id": signal.id,
            "wallet": signal.wallet,
            "mint": signal.mint,
            "side": side_str(signal.side),
            "leader_signature": signal.leader_signature,
            "slot": signal.slot,
            "leader_at": rfc3339(signal.leader_at)?,
            "detected_at": rfc3339(signal.detected_at)?,
            "fill_at": signal.fill_at.map(rfc3339).transpose()?,
            "leader_price_usd": bounded_decimal(signal.leader_price_usd, true),
            "our_price_usd": signal.our_price_usd.map(|p| bounded_decimal(p, true)),
            "lateness_bps": signal.lateness_bps.map(bps),
            "outcome": outcome,
            "skip_reason": skip_reason,
            "trip_id": trip_id,
            "strategy_version": signal.strategy_version,
        }),
    )
    .await?;
    Ok(())
}

#[derive(Deserialize)]
struct SignalRow {
    id: String,
    wallet: String,
    mint: String,
    side: String,
    leader_signature: String,
    slot: u64,
    #[serde(with = "time::serde::rfc3339")]
    leader_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    detected_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    fill_at: Option<OffsetDateTime>,
    leader_price_usd: String,
    our_price_usd: Option<String>,
    lateness_bps: Option<i64>,
    outcome: String,
    skip_reason: Option<String>,
    trip_id: Option<String>,
    strategy_version: u32,
}

impl TryFrom<SignalRow> for Signal {
    type Error = MemecoinStoreError;

    fn try_from(row: SignalRow) -> Result<Self> {
        let outcome = match (row.outcome.as_str(), row.trip_id, row.skip_reason) {
            ("entered", Some(trip_id), None) => Outcome::Entered { trip_id },
            ("shadow", None, None) => Outcome::Shadow,
            ("skipped", None, Some(reason)) => Outcome::Skipped(SkipReason::parse(&reason)?),
            _ => return Err(MemecoinStoreError::InvalidData),
        };
        Ok(Self {
            side: match row.side.as_str() {
                "buy" => Side::Buy,
                "sell" => Side::Sell,
                _ => return Err(MemecoinStoreError::InvalidData),
            },
            id: row.id,
            wallet: row.wallet,
            mint: row.mint,
            leader_signature: row.leader_signature,
            slot: row.slot,
            leader_at: row.leader_at,
            detected_at: row.detected_at,
            fill_at: row.fill_at,
            leader_price_usd: decimal(&row.leader_price_usd)?,
            our_price_usd: row.our_price_usd.as_deref().map(decimal).transpose()?,
            lateness_bps: row.lateness_bps,
            outcome,
            strategy_version: row.strategy_version,
        })
    }
}

const SIGNAL_FIELDS: &str = "record::id(id) AS id, wallet, mint, side, leader_signature, slot, \
     leader_at, detected_at, fill_at, leader_price_usd, our_price_usd, lateness_bps, outcome, \
     skip_reason, trip_id, strategy_version";

/// Signals detected at or after `since`, of `wallet` alone when given,
/// oldest first, at most `limit` (capped at [`MAX_SIGNALS`]; the newest are
/// kept).
pub async fn list_signals(
    db: &Database,
    wallet: Option<&str>,
    since: OffsetDateTime,
    limit: usize,
) -> Result<Vec<Signal>> {
    if wallet.is_some_and(|w| !valid_address(w)) {
        return Err(MemecoinStoreError::InvalidData);
    }
    let filter = if wallet.is_some() {
        "wallet = $wallet AND "
    } else {
        ""
    };
    let mut rows: Vec<SignalRow> = rows(
        db,
        &format!(
            "SELECT {SIGNAL_FIELDS} FROM memecoin_copy_signals \
             WHERE {filter}detected_at >= <datetime>$since \
             ORDER BY detected_at DESC, id DESC LIMIT $limit"
        ),
        json!({
            "wallet": wallet,
            "since": rfc3339(since)?,
            "limit": limit.min(MAX_SIGNALS),
        }),
    )
    .await?;
    rows.reverse();
    rows.into_iter().map(Signal::try_from).collect()
}

/// The leader's buy that opened a copy trip.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TripLeader {
    pub trip_id: String,
    pub wallet: String,
    /// The leader's transaction we copied, and its slot.
    pub leader_signature: String,
    pub slot: u64,
}

/// The leader's buy that opened each of `trip_ids`.
pub async fn trip_wallets(db: &Database, trip_ids: &[&str]) -> Result<Vec<TripLeader>> {
    if trip_ids.is_empty() {
        return Ok(Vec::new());
    }
    rows(
        db,
        "SELECT trip_id, wallet, leader_signature, slot FROM memecoin_copy_signals \
         WHERE outcome = 'entered' AND side = 'buy' AND trip_id IN $ids LIMIT $limit",
        json!({"ids": trip_ids, "limit": MAX_SIGNALS}),
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use time::Duration;

    use super::*;

    const WALLET: &str = "6pKzXHu1bVW9QY2HzVYtBVAp8fyhv7AjSoq2N3gX2LpQ";
    const MINT: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";

    fn d(value: &str) -> Decimal {
        Decimal::from_str(value).unwrap()
    }

    #[test]
    fn decimals_are_held_to_the_schema_range() {
        assert_eq!(bounded_decimal(d("12.500"), false), "12.5");
        assert_eq!(bounded_decimal(d("-3"), true), "0");
        let big = Decimal::MAX;
        assert_eq!(bounded_decimal(big, false), "99999999999999999999");
        assert_eq!(bounded_decimal(-big, false), "-99999999999999999999");
        assert_eq!(bps(i64::MAX), MAX_BPS);
        assert_eq!(bps(-20_000), MIN_BPS);
    }

    fn signal(id: &str, at: OffsetDateTime, outcome: Outcome) -> Signal {
        Signal {
            id: id.into(),
            wallet: WALLET.into(),
            mint: MINT.into(),
            side: Side::Buy,
            leader_signature: "5".repeat(87),
            slot: 300_000_000,
            leader_at: at - Duration::seconds(5),
            detected_at: at,
            fill_at: Some(at + Duration::seconds(2)),
            leader_price_usd: d("0.0001"),
            our_price_usd: Some(d("0.000105")),
            lateness_bps: Some(500),
            outcome,
            strategy_version: 1_000_004,
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn copy_wallets_and_signals_round_trip_and_prune(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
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
        let now = OffsetDateTime::now_utc();

        // Added once, as a candidate.
        assert!(add_wallet(&db, WALLET, WalletSource::Owner, "profile").await?);
        assert!(!add_wallet(&db, WALLET, WalletSource::Discovered, "harvest").await?);
        assert!(add_wallet(&db, "bad", WalletSource::Owner, "profile")
            .await
            .is_err());

        // Stats are clamped; source and status stay.
        let stats = WalletStats {
            score: Some(d("1234.5")),
            round_trips: 5_000_000,
            active_days: 400,
            median_hold_secs: Some(-5),
            median_return_bps: Some(i64::MAX),
            max_drawdown_usd: Some(d("-10")),
            last_trade_at: Some(now),
            scored_at: Some(now),
            ..WalletStats::default()
        };
        upsert_wallet(&db, WALLET, WalletSource::Discovered, &stats, "score").await?;
        let other = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
        upsert_wallet(&db, other, WalletSource::Discovered, &stats, "harvest").await?;
        let wallets = list_wallets(&db).await?;
        assert_eq!(wallets.len(), 2);
        let w = wallets.iter().find(|w| w.address == WALLET).unwrap();
        assert_eq!(w.source, WalletSource::Owner);
        assert_eq!(w.status, WalletStatus::Candidate);
        assert_eq!(w.changed_by, "profile");
        assert_eq!(w.stats.round_trips, MAX_COUNT);
        assert_eq!(w.stats.active_days, MAX_ACTIVE_DAYS);
        assert_eq!(w.stats.median_hold_secs, Some(0));
        assert_eq!(w.stats.median_return_bps, Some(MAX_BPS));
        assert_eq!(w.stats.max_drawdown_usd, Some(Decimal::ZERO));
        assert_eq!(w.stats.score, Some(d("1234.5")));
        let o = wallets.iter().find(|w| w.address == other).unwrap();
        assert_eq!(o.source, WalletSource::Discovered);

        // A drop needs its reason, and only a drop has one.
        assert!(
            set_status(&db, WALLET, WalletStatus::Dropped, None, "score")
                .await
                .is_err()
        );
        assert!(set_status(
            &db,
            WALLET,
            WalletStatus::Probation,
            Some(DropReason::Inactive),
            "score"
        )
        .await
        .is_err());
        assert!(
            set_status(
                &db,
                WALLET,
                WalletStatus::Dropped,
                Some(DropReason::Clustered),
                "score"
            )
            .await?
        );
        assert!(set_status(&db, WALLET, WalletStatus::Followed, None, "score").await?);
        assert!(set_owner_disabled(&db, WALLET, true, "owner").await?);
        assert!(!set_owner_disabled(&db, "4".repeat(44).as_str(), true, "owner").await?);
        let w = list_wallets(&db).await?;
        let w = w.iter().find(|w| w.address == WALLET).unwrap();
        assert_eq!(
            (w.status, w.drop_reason, w.disabled_by_owner),
            (WalletStatus::Followed, None, true)
        );
        // The owner's enable puts a followed wallet back on probation with
        // its shadow count reset; a candidate stays a candidate.
        let shadowed = WalletStats {
            shadow_signals: 12,
            ..WalletStats::default()
        };
        upsert_wallet(&db, WALLET, WalletSource::Owner, &shadowed, "score").await?;
        assert!(owner_enable(&db, WALLET, "device-1").await?);
        assert!(!owner_enable(&db, "4".repeat(44).as_str(), "device-1").await?);
        let w = wallet(&db, WALLET).await?.unwrap();
        assert_eq!(
            (w.status, w.disabled_by_owner, w.stats.shadow_signals),
            (WalletStatus::Probation, false, 0)
        );
        assert_eq!(w.changed_by, "device-1");
        upsert_wallet(&db, WALLET, WalletSource::Owner, &shadowed, "score").await?;
        set_owner_disabled(&db, WALLET, true, "owner").await?;
        assert!(owner_enable(&db, WALLET, "device-1").await?);
        let w = wallet(&db, WALLET).await?.unwrap();
        assert_eq!(
            (w.status, w.stats.shadow_signals),
            (WalletStatus::Probation, 0)
        );
        let o = wallet(&db, other).await?.unwrap();
        assert!(owner_enable(&db, other, "device-1").await?);
        let o2 = wallet(&db, other).await?.unwrap();
        assert_eq!(
            (o2.status, o2.stats.shadow_signals),
            (WalletStatus::Candidate, o.stats.shadow_signals)
        );
        // The scoring's writes apply only while the wallet is as it read
        // it: an owner's enable (or disable, or Claude's drop) meanwhile
        // wins, and nothing is written.
        set_status(&db, WALLET, WalletStatus::Followed, None, "score").await?;
        let seen = wallet(&db, WALLET).await?.unwrap().seen();
        let scored = WalletStats {
            shadow_signals: 30,
            ..WalletStats::default()
        };
        assert!(record_stats(&db, WALLET, &scored, seen).await?);
        set_owner_disabled(&db, WALLET, true, "owner").await?;
        assert!(owner_enable(&db, WALLET, "device-1").await?);
        assert!(!record_stats(&db, WALLET, &scored, seen).await?);
        assert!(!set_status_seen(&db, WALLET, WalletStatus::Followed, None, "score", seen).await?);
        let w = wallet(&db, WALLET).await?.unwrap();
        assert_eq!(
            (w.status, w.stats.shadow_signals),
            (WalletStatus::Probation, 0)
        );
        // Unchanged since: both apply.
        let seen = w.seen();
        assert!(record_stats(&db, WALLET, &scored, seen).await?);
        assert!(set_status_seen(&db, WALLET, WalletStatus::Followed, None, "score", seen).await?);
        // A disabled wallet is never moved by the scoring.
        let seen = wallet(&db, WALLET).await?.unwrap().seen();
        set_owner_disabled(&db, WALLET, true, "owner").await?;
        let disabled = wallet(&db, WALLET).await?.unwrap();
        let seen = Seen {
            changed_at: disabled.changed_at,
            ..seen
        };
        assert!(!set_status_seen(&db, WALLET, WalletStatus::Candidate, None, "score", seen).await?);
        // Only a discovered candidate is removed.
        assert!(!remove_candidate(&db, WALLET, disabled.seen()).await?);
        let third = "4Nd1mBQtrMJVYVfKf2PJy9NZUZdTAsp7D4xWLs4gDB4T";
        add_wallet(&db, third, WalletSource::Discovered, "harvest").await?;
        // Not once the owner disabled it after the scoring read it: the
        // row and its flag stay.
        let seen = wallet(&db, third).await?.unwrap().seen();
        set_owner_disabled(&db, third, true, "owner").await?;
        assert!(!remove_candidate(&db, third, seen).await?);
        let t = wallet(&db, third).await?.unwrap();
        assert!(t.disabled_by_owner);
        assert!(!remove_candidate(&db, third, t.seen()).await?);
        assert!(wallet(&db, third).await?.unwrap().disabled_by_owner);
        set_owner_disabled(&db, third, false, "owner").await?;
        let seen = wallet(&db, third).await?.unwrap().seen();
        assert!(remove_candidate(&db, third, seen).await?);
        assert!(!list_wallets(&db).await?.iter().any(|w| w.address == third));
        // A dropped wallet is no longer listed, and never added again.
        assert!(
            set_status(
                &db,
                other,
                WalletStatus::Dropped,
                Some(DropReason::TooFast),
                "score"
            )
            .await?
        );
        assert_eq!(list_wallets(&db).await?.len(), 1);
        assert!(!add_wallet(&db, other, WalletSource::Discovered, "harvest").await?);
        // The owner's enable never brings a dropped wallet back.
        set_owner_disabled(&db, other, true, "owner").await?;
        assert!(owner_enable(&db, other, "device-1").await?);
        let o = wallet(&db, other).await?.unwrap();
        assert_eq!(
            (o.status, o.drop_reason, o.disabled_by_owner),
            (WalletStatus::Dropped, Some(DropReason::TooFast), false)
        );
        // Read alone, or among the dropped ones.
        let dropped = list_dropped(&db, 10).await?;
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].address, other);
        assert_eq!(
            wallet(&db, other).await?.and_then(|w| w.drop_reason),
            Some(DropReason::TooFast)
        );
        assert!(wallet(&db, WALLET)
            .await?
            .is_some_and(|w| w.disabled_by_owner));
        assert_eq!(wallet(&db, "4".repeat(44).as_str()).await?, None);
        assert!(wallet(&db, "bad").await.is_err());

        // Signals: outcome, trip and reason fit together; old ones are pruned.
        insert_signal(
            &db,
            &signal(
                "s1",
                now,
                Outcome::Entered {
                    trip_id: "t1".into(),
                },
            ),
        )
        .await?;
        insert_signal(&db, &signal("s2", now, Outcome::Shadow)).await?;
        let mut stale = signal("s3", now, Outcome::Skipped(SkipReason::Stale));
        stale.our_price_usd = None;
        stale.fill_at = None;
        stale.lateness_bps = Some(i64::MIN);
        insert_signal(&db, &stale).await?;
        insert_signal(
            &db,
            &signal(
                "old",
                now - Duration::days(91),
                Outcome::Skipped(SkipReason::QueueFull),
            ),
        )
        .await?;
        let mut bad = signal("bad", now, Outcome::Shadow);
        bad.leader_signature = "short".into();
        assert!(insert_signal(&db, &bad).await.is_err());

        let listed = list_signals(&db, Some(WALLET), now - Duration::days(1), 10).await?;
        assert_eq!(listed.len(), 3);
        assert_eq!(
            listed[0].outcome,
            Outcome::Entered {
                trip_id: "t1".into()
            }
        );
        assert_eq!(
            listed.iter().find(|s| s.id == "s3").unwrap().lateness_bps,
            Some(MIN_BPS)
        );
        assert_eq!(
            listed.iter().find(|s| s.id == "s2").unwrap(),
            &signal("s2", now, Outcome::Shadow)
        );
        assert!(list_signals(&db, Some(other), now - Duration::days(1), 10)
            .await?
            .is_empty());
        assert_eq!(
            list_signals(&db, None, now - Duration::days(100), 10)
                .await?
                .len(),
            4
        );
        assert_eq!(
            trip_wallets(&db, &["t1", "t2"]).await?,
            [TripLeader {
                trip_id: "t1".into(),
                wallet: WALLET.into(),
                leader_signature: "5".repeat(87),
                slot: 300_000_000,
            }]
        );

        super::super::super::store::prune(&db).await?;
        assert_eq!(
            list_signals(&db, None, now - Duration::days(100), 10)
                .await?
                .len(),
            3
        );
        Ok(())
    }
}
