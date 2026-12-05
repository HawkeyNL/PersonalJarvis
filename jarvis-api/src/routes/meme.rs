//! Memecoin PAPER trader for the owner. Writes only reduce activity (pause,
//! disable a strategy or a copy wallet), except enabling a strategy or a
//! copy wallet again, which needs the owner's device signature. Resuming is
//! configuration-only. Money is returned as decimal strings.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use jarvis_identity as identity;
use jarvis_onchain::config::StrategyConfig;
use jarvis_onchain::copy as onchain_copy;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::audit::record_security_event;
use crate::error::{bad_request, unauthorized};
use crate::memecoin::copy::{score::INSIDER_GATE_EVALUATED, store as copy_store};
use crate::memecoin::{agent, announce, store, EnableChallenge, ENABLE_CHALLENGE_TTL};
use crate::rate_limit::allow_authenticated_device;
use crate::{validation, AppState, Authed};
use jarvis_client_core::realtime::Event;

const DEFAULT_LIMIT: usize = 50;
const DB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

type ApiResult = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn unavailable() -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": "paper trader data unavailable" })),
    )
}

async fn bounded<T>(
    future: impl std::future::Future<Output = Result<T, store::MemecoinStoreError>>,
) -> Result<T, (StatusCode, Json<Value>)> {
    match tokio::time::timeout(DB_TIMEOUT, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => {
            tracing::warn!(%error, "memecoin paper read failed");
            Err(unavailable())
        }
        Err(_) => Err(unavailable()),
    }
}

fn ts(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_default()
}

fn money(value: Decimal) -> String {
    value.normalize().to_string()
}

#[derive(Deserialize)]
pub(crate) struct LimitQuery {
    limit: Option<usize>,
}

fn limit(query: &LimitQuery) -> Result<usize, (StatusCode, Json<Value>)> {
    match query.limit {
        None => Ok(DEFAULT_LIMIT),
        Some(limit) if (1..=store::MAX_LIST).contains(&limit) => Ok(limit),
        Some(_) => Err(bad_request("limit must be 1 to 100")),
    }
}

pub(crate) async fn overview(_authed: Authed, State(state): State<AppState>) -> ApiResult {
    let control = bounded(store::control(&state.db)).await?;
    let handle = &state.memecoin;
    let mut body = json!({
        "mode": "paper",
        "enabled": handle.enabled(),
        "running": handle.running(),
        "paused": control.paused || handle.paused(),
        "paused_at": control.paused_at.map(ts),
        "last_error": handle.last_error(),
        "resume": "configuration only (JARVIS_MEMECOIN_PAPER_RESUME_PAUSED_AT)",
        "agent": handle.agent().map(|status| {
            let budget = status.budget;
            json!({
                "calling": status.calling,
                "calls_last_hour": budget.calls_last_hour,
                "calls_last_day": budget.calls_last_day,
                "max_calls_per_hour": status.settings.max_calls_per_hour,
                "max_calls_per_day": status.settings.max_calls_per_day,
                "last_call_at": budget.last_call_at.map(ts),
                "paused_until": budget.paused_until.map(ts),
                "backoff_until": budget.backoff_until.map(ts),
            })
        }),
    });
    if let Some(view) = handle.view() {
        // Deprecated: see `PaperView::strategy_version`.
        body["strategy_version"] = view.strategy_version.into();
        body["as_of"] = ts(view.at).into();
        body["stake_usd"] = money(view.stake_usd).into();
        body["equity_usd"] = money(view.equity_usd).into();
        body["pnl"] = json!({
            "realised_usd": money(view.pnl.realised_usd),
            "unrealised_usd": money(view.pnl.unrealised_usd),
            "failed_tx_fees_usd": money(view.pnl.failed_tx_fees_usd),
            "ai_cost_usd": money(view.pnl.ai_cost_usd),
            "net_usd": money(view.pnl.net_usd),
        });
        body["open_positions"] = view
            .open
            .iter()
            .map(|p| {
                json!({
                    "mint": p.mint,
                    "strategy_version": p.strategy_version,
                    "tokens": money(p.tokens),
                    "cost_usd": money(p.cost_usd),
                    "value_usd": p.value_usd.map(money),
                    "opened_at": ts(p.opened_at),
                    "exit_failures": p.exit_failures,
                    "stuck": p.stuck,
                })
            })
            .collect::<Vec<_>>()
            .into();
        let gate = view.gate;
        body["gate"] = json!({
            "closed_trades": gate.closed_trades,
            "min_closed_trades": jarvis_onchain::gate::MIN_CLOSED_TRADES,
            "duration_days": gate.duration.whole_days(),
            "min_duration_days": jarvis_onchain::gate::MIN_DURATION.whole_days(),
            "trading_days": gate.trading_days,
            "min_trading_days": jarvis_onchain::gate::MIN_TRADING_DAYS,
            "net_result_usd": money(gate.net_result_usd),
            "net_expectancy_usd": money(gate.net_expectancy_usd),
            "enough_trades": gate.enough_trades,
            "enough_time": gate.enough_time,
            "enough_days": gate.enough_days,
            "positive_expectancy": gate.positive_expectancy,
            "passed": gate.passed,
        });
        body["goal"] = json!({
            "multiple_target": money(view.goal_multiple),
            "multiple": view.goal.map(|g| money(g.multiple)),
            "fraction_to_goal": view.goal.map(|g| money(g.fraction_to_goal)),
            "remaining_usd": view.goal.map(|g| money(g.remaining_usd)),
            "reached": view.goal.map(|g| g.reached),
        });
    }
    Ok(Json(body))
}

#[derive(Deserialize)]
pub(crate) struct CandidatesQuery {
    limit: Option<usize>,
    before: Option<String>,
}

/// The longest paging cursor accepted.
pub(crate) const MAX_CURSOR: usize = 128;

/// An opaque, URL-safe position: `<observed_at unix nanos>.<hex record id>`.
/// Core's ids are 36-character UUIDs, so a cursor is about 92 bytes.
pub(crate) fn encode_cursor(observed_at: OffsetDateTime, id: &str) -> String {
    format!("{}.{}", observed_at.unix_timestamp_nanos(), hex::encode(id))
}

pub(crate) fn decode_cursor(cursor: &str) -> Option<(OffsetDateTime, String)> {
    if cursor.len() > MAX_CURSOR {
        return None;
    }
    let (nanos, id) = cursor.split_once('.')?;
    if nanos.is_empty() || !nanos.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let at = OffsetDateTime::from_unix_timestamp_nanos(nanos.parse().ok()?).ok()?;
    let id = String::from_utf8(hex::decode(id).ok()?).ok()?;
    (!id.is_empty()).then_some((at, id))
}

/// Newest first; `before` (a previous `next_before`) continues with older
/// rows. `next_before` is present only when older rows exist.
pub(crate) async fn candidates(
    _authed: Authed,
    State(state): State<AppState>,
    Query(query): Query<CandidatesQuery>,
) -> ApiResult {
    let limit = limit(&LimitQuery { limit: query.limit })?;
    let before = match query.before.as_deref() {
        None => None,
        Some(cursor) => Some(decode_cursor(cursor).ok_or_else(|| bad_request("invalid cursor"))?),
    };
    let before = before.as_ref().map(|(at, id)| (*at, id.as_str()));
    let (rows, more) = bounded(store::recent_candidates(&state.db, limit, before)).await?;
    let next_before = rows
        .last()
        .filter(|_| more)
        .map(|c| encode_cursor(c.observed_at, &c.id));
    let mut body = json!({
        "candidates": rows.into_iter().map(|c| json!({
            "mint": c.mint,
            "observed_at": ts(c.observed_at),
            "strategy_version": c.strategy_version,
            "verdict": if c.reason.is_none() { "accept" } else { "reject" },
            "reason": c.reason,
            "price_usd": c.price_usd.map(money),
            "liquidity_usd": c.liquidity_usd.map(money),
        })).collect::<Vec<_>>(),
    });
    if let Some(cursor) = next_before {
        body["next_before"] = cursor.into();
    }
    Ok(Json(body))
}

pub(crate) async fn trades(
    _authed: Authed,
    State(state): State<AppState>,
    Query(query): Query<LimitQuery>,
) -> ApiResult {
    let rows = bounded(store::recent_closed_trips(&state.db, limit(&query)?)).await?;
    Ok(Json(json!({
        "trades": rows.into_iter().filter_map(|t| {
            let close = t.close?;
            Some(json!({
                "mint": t.mint,
                "strategy_version": t.strategy_version,
                "tokens": money(t.tokens),
                "cost_usd": money(t.cost_usd),
                "opened_at": ts(t.opened_at),
                "closed_at": ts(close.closed_at),
                "usd_out": money(close.usd_out),
                "exit_fees_usd": money(close.exit_fees_usd),
                "net_pnl_usd": money(close.net_pnl_usd),
                "exit_reason": close.exit_reason,
            }))
        }).collect::<Vec<_>>(),
    })))
}

/// Pause paper entries. Tightening only: it takes effect in memory at once,
/// then persists; exits keep running.
pub(crate) async fn pause(authed: Authed, State(state): State<AppState>) -> ApiResult {
    state.memecoin.pause_now();
    let device = authed.device.id.to_string();
    let persisted = bounded(store::pause(&state.db, &device)).await;
    record_security_event(
        &state,
        Some(authed.device.id),
        "memecoin.paper.pause",
        if persisted.is_ok() {
            "paused"
        } else {
            "paused_unpersisted"
        },
        None,
    )
    .await;
    persisted?;
    Ok(Json(json!({ "paused": true })))
}

/// Strategy changes per device and minute (disable, challenge, enable).
const STRATEGY_WRITES_PER_MIN: u32 = 30;
/// Versions listed per strategy, newest first.
const VERSIONS_LISTED: usize = 20;

fn error(status: StatusCode, message: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": message })))
}

fn not_found() -> (StatusCode, Json<Value>) {
    error(StatusCode::NOT_FOUND, "no such strategy")
}

fn strategy_id(id: &str) -> Result<(), (StatusCode, Json<Value>)> {
    let valid = (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid {
        Ok(())
    } else {
        Err(bad_request("invalid strategy id"))
    }
}

fn throttle(state: &AppState, authed: &Authed) -> Result<(), (StatusCode, Json<Value>)> {
    if allow_authenticated_device(
        state,
        authed.device.id,
        "meme-strategy",
        STRATEGY_WRITES_PER_MIN,
    ) {
        Ok(())
    } else {
        Err(error(StatusCode::TOO_MANY_REQUESTS, "rate limited"))
    }
}

fn performance(p: &store::StrategyPerformance) -> Value {
    json!({
        "trades": p.closed.trades,
        "net_usd": money(p.net_usd),
        "costs_usd": money(p.costs_usd),
        "expectancy_usd": money(p.closed.expectancy_usd),
        "win_rate_bps": p.closed.win_rate_bps,
        "max_drawdown_usd": money(p.closed.max_drawdown_usd),
        "profit_factor": p.closed.profit_factor.map(money),
    })
}

async fn find_strategy(
    state: &AppState,
    id: &str,
) -> Result<store::Strategy, (StatusCode, Json<Value>)> {
    bounded(store::list_strategies(&state.db))
        .await?
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(not_found)
}

/// The parameter JSON of `strategy`'s active version, recorded for it.
async fn active_params(
    state: &AppState,
    strategy: &store::Strategy,
) -> Result<String, (StatusCode, Json<Value>)> {
    match bounded(store::version_params(&state.db, strategy.active_version)).await? {
        Some((Some(owner), params)) if owner == strategy.id => Ok(params),
        _ => Err(unavailable()),
    }
}

fn strategy_row(
    strategy: &store::Strategy,
    family: Option<Value>,
    perf: &store::StrategyPerformance,
) -> Value {
    json!({
        "id": strategy.id,
        "family": family,
        "active_version": strategy.active_version,
        "enabled": strategy.enabled,
        "disabled_by_owner": strategy.disabled_by_owner,
        "changed_at": ts(strategy.changed_at),
        "changed_by": strategy.changed_by,
        "performance": performance(perf),
    })
}

fn family(params: &str) -> Option<Value> {
    serde_json::from_str::<StrategyConfig>(params)
        .ok()
        .and_then(|config| serde_json::to_value(config.family).ok())
}

pub(crate) async fn strategies(_authed: Authed, State(state): State<AppState>) -> ApiResult {
    let mut rows = Vec::new();
    for strategy in bounded(store::list_strategies(&state.db)).await? {
        let perf = bounded(store::strategy_performance(&state.db, &strategy.id)).await?;
        let params = bounded(store::version_params(&state.db, strategy.active_version)).await?;
        let family = params.and_then(|(_, params)| family(&params));
        rows.push(strategy_row(&strategy, family, &perf));
    }
    Ok(Json(json!({ "strategies": rows })))
}

/// One strategy with its newest versions: each version's config, the
/// per-field diff to its parent (computed by Core), the author's rationale
/// (display only) and the stored backtest; its paper results and the latest
/// gate snapshot of the active version.
pub(crate) async fn strategy(
    _authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult {
    strategy_id(&id)?;
    let strategy = find_strategy(&state, &id).await?;
    let versions = bounded(store::list_strategy_versions(
        &state.db,
        &id,
        VERSIONS_LISTED,
    ))
    .await?;
    let parse = |params: &str| serde_json::from_str::<StrategyConfig>(params).ok();
    let mut listed = Vec::with_capacity(versions.len());
    for version in &versions {
        let config = parse(&version.params);
        let parent = match version.parent_version {
            None => None,
            Some(parent) => match versions.iter().find(|v| v.version == parent) {
                Some(v) => parse(&v.params),
                None => bounded(store::version_params(&state.db, parent))
                    .await?
                    .and_then(|(_, params)| parse(&params)),
            },
        };
        let diff = config
            .as_ref()
            .zip(parent.as_ref())
            .map(|(config, parent)| agent::config_diff(parent, config));
        listed.push(json!({
            "version": version.version,
            "parent_version": version.parent_version,
            "author": match version.author {
                store::StrategyAuthor::Seed => "seed",
                store::StrategyAuthor::Claude => "claude",
            },
            "created_at": ts(version.created_at),
            "config": config,
            "diff": diff,
            "rationale": version.rationale,
            "backtest": version.backtest.as_deref().and_then(|b| serde_json::from_str::<Value>(b).ok()),
        }));
    }
    let perf = bounded(store::strategy_performance(&state.db, &id)).await?;
    let gate = bounded(store::latest_gate_snapshot(
        &state.db,
        strategy.active_version,
    ))
    .await?
    .map(|g| {
        let days = i64::try_from(g.duration_secs / 86_400).unwrap_or(i64::MAX);
        json!({
            "at": ts(g.at),
            "closed_trades": g.closed_trades,
            "min_closed_trades": jarvis_onchain::gate::MIN_CLOSED_TRADES,
            "duration_days": days,
            "min_duration_days": jarvis_onchain::gate::MIN_DURATION.whole_days(),
            "trading_days": g.trading_days,
            "min_trading_days": jarvis_onchain::gate::MIN_TRADING_DAYS,
            "net_result_usd": money(g.net_result_usd),
            "net_expectancy_usd": money(g.net_expectancy_usd),
        })
    });
    let active = versions
        .iter()
        .find(|v| v.version == strategy.active_version);
    let mut body = strategy_row(&strategy, active.and_then(|v| family(&v.params)), &perf);
    body["active_config_sha256"] = active
        .map(|v| hex::encode(Sha256::digest(v.params.as_bytes())))
        .into();
    body["versions"] = listed.into();
    body["gate"] = gate.into();
    Ok(Json(body))
}

/// Disable a strategy at once: no signature, the owner's session suffices.
/// Its open positions keep exiting. Audited.
pub(crate) async fn disable(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult {
    strategy_id(&id)?;
    throttle(&state, &authed)?;
    // In memory first, so entries stop within the running tick, even when
    // the database cannot be reached.
    state.memecoin.disable_now(&id);
    let device = authed.device.id.to_string();
    let changed = bounded(store::set_strategy_enabled(
        &state.db, &id, false, true, &device,
    ))
    .await;
    let outcome = match &changed {
        Ok(true) => "disabled",
        Ok(false) => "not_found",
        Err(_) => "disabled_unpersisted",
    };
    record_security_event(
        &state,
        Some(authed.device.id),
        "memecoin.strategy.disable",
        outcome,
        Some(&id),
    )
    .await;
    if !changed? {
        state.memecoin.clear_disabled(&id);
        return Err(not_found());
    }
    if let Ok(strategy) = find_strategy(&state, &id).await {
        announce(
            Some(&state.realtime),
            Event::MemeStrategyChanged {
                strategy_id: id.clone(),
                version: strategy.active_version,
                enabled: false,
            },
        );
    }
    Ok(Json(json!({ "strategy_id": id, "enabled": false })))
}

/// A single-use challenge for enabling a disabled strategy, bound to its
/// active version. Only a device that can approve may ask for one.
pub(crate) async fn enable_challenge(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult {
    strategy_id(&id)?;
    throttle(&state, &authed)?;
    if !identity::surreal::APPROVER_PLATFORMS.contains(&authed.device.platform.as_str()) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "this device cannot approve a strategy enable",
        ));
    }
    let strategy = find_strategy(&state, &id).await?;
    if strategy.enabled {
        return Err(error(StatusCode::CONFLICT, "strategy is already enabled"));
    }
    let params = active_params(&state, &strategy).await?;
    let mut nonce = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);
    let now = OffsetDateTime::now_utc();
    let challenge = EnableChallenge {
        strategy_id: id.clone(),
        version: strategy.active_version,
        config_sha256: Sha256::digest(params.as_bytes()).into(),
        nonce,
        expires_at: now + ENABLE_CHALLENGE_TTL,
    };
    let body = json!({
        "strategy_id": id,
        "version": challenge.version,
        "config_sha256": hex::encode(challenge.config_sha256),
        // The exact bytes `config_sha256` hashes, so the device can hash
        // what it shows.
        "config_json": params,
        "nonce": hex::encode(nonce),
        "expires_at": ts(challenge.expires_at),
        "message": jarvis_client_core::MEME_STRATEGY_ENABLE_MESSAGE_V1,
    });
    let issued = state
        .memecoin
        .enable_challenges
        .lock()
        .map(|mut open| open.issue(authed.device.id, challenge, now))
        .unwrap_or(false);
    record_security_event(
        &state,
        Some(authed.device.id),
        "memecoin.strategy.enable_challenge",
        if issued { "issued" } else { "refused" },
        Some(&id),
    )
    .await;
    if !issued {
        return Err(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many open enable challenges",
        ));
    }
    Ok(Json(body))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnableReq {
    signature: String,
}

/// Enable a strategy with the owner's device signature over
/// `meme_strategy_enable_message` for the device's open challenge. The
/// challenge is used up by this call, whatever its outcome. Audited.
pub(crate) async fn enable(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<EnableReq>,
) -> ApiResult {
    strategy_id(&id)?;
    throttle(&state, &authed)?;
    if !validation::is_hex_of_len(&req.signature, validation::ED25519_SIGNATURE_HEX_LEN) {
        return Err(bad_request("invalid signature"));
    }
    let signature = hex::decode(&req.signature).map_err(|_| bad_request("invalid signature"))?;
    let now = OffsetDateTime::now_utc();
    let challenge = state
        .memecoin
        .enable_challenges
        .lock()
        .ok()
        .and_then(|mut open| open.take(authed.device.id, &id, now));
    let audit = |outcome: &'static str| {
        record_security_event(
            &state,
            Some(authed.device.id),
            "memecoin.strategy.enable",
            outcome,
            Some(&id),
        )
    };
    let Some(challenge) = challenge else {
        audit("no_challenge").await;
        return Err(error(
            StatusCode::CONFLICT,
            "no open enable challenge; request a new one",
        ));
    };
    let message = jarvis_client_core::meme_strategy_enable_message(
        &id,
        challenge.version,
        &challenge.config_sha256,
        &challenge.nonce,
        authed.device.id,
    )
    .map_err(|_| bad_request("invalid strategy id"))?;
    let verified = identity::verify_device_signature(
        &state.db,
        authed.user.id,
        authed.device.id,
        &message,
        &signature,
    )
    .await;
    if verified.is_err() {
        audit("denied").await;
        return Err(unauthorized());
    }
    // Still the version and parameters the device signed for.
    let device = authed.device.id.to_string();
    let enabled = async {
        let strategy = find_strategy(&state, &id).await?;
        let params = active_params(&state, &strategy).await?;
        let same = strategy.active_version == challenge.version
            && <[u8; 32]>::from(Sha256::digest(params.as_bytes())) == challenge.config_sha256;
        if !same {
            return Ok(false);
        }
        let enable = store::enable_strategy_version(&state.db, &id, challenge.version, &device);
        bounded(enable).await
    }
    .await;
    let enabled = match enabled {
        Ok(enabled) => enabled,
        Err(failure) => {
            audit("store_failed").await;
            return Err(failure);
        }
    };
    if !enabled {
        audit("changed").await;
        return Err(error(
            StatusCode::CONFLICT,
            "strategy changed; request a new challenge",
        ));
    }
    state.memecoin.clear_disabled(&id);
    audit("enabled").await;
    announce(
        Some(&state.realtime),
        Event::MemeStrategyChanged {
            strategy_id: id.clone(),
            version: challenge.version,
            enabled: true,
        },
    );
    Ok(Json(json!({
        "strategy_id": id,
        "version": challenge.version,
        "enabled": true,
    })))
}

/// The strategy agent's decisions, newest first. Rationales are display
/// only.
pub(crate) async fn decisions(
    _authed: Authed,
    State(state): State<AppState>,
    Query(query): Query<LimitQuery>,
) -> ApiResult {
    let rows = bounded(store::recent_decisions(&state.db, limit(&query)?)).await?;
    Ok(Json(json!({
        "decisions": rows.into_iter().map(|d| json!({
            "id": d.id,
            "at": ts(d.at),
            "call_id": d.call_id,
            "kind": d.kind,
            "strategy_version": d.strategy_version,
            "mint": d.mint,
            "size_bps": d.size_bps,
            "reason_code": d.reason_code,
            "rationale": d.rationale,
            "model": d.model,
            "input_tokens": d.input_tokens,
            "output_tokens": d.output_tokens,
        })).collect::<Vec<_>>(),
    })))
}

/// Copy signals listed by default, and at most.
const DEFAULT_SIGNALS: usize = 50;
const MAX_SIGNALS_LISTED: usize = 200;
/// Signals shown with one wallet, newest first.
const WALLET_SIGNALS: usize = 20;
/// Copy wallet changes per device and minute (disable, challenge, enable).
const COPY_WRITES_PER_MIN: u32 = 30;

fn no_wallet() -> (StatusCode, Json<Value>) {
    error(StatusCode::NOT_FOUND, "no such copy wallet")
}

fn copy_off() -> (StatusCode, Json<Value>) {
    error(StatusCode::SERVICE_UNAVAILABLE, "copy is off")
}

fn wallet_address(address: &str) -> Result<(), (StatusCode, Json<Value>)> {
    if jarvis_onchain::profile::is_mint(address) {
        Ok(())
    } else {
        Err(bad_request("invalid wallet address"))
    }
}

fn copy_throttle(state: &AppState, authed: &Authed) -> Result<(), (StatusCode, Json<Value>)> {
    if allow_authenticated_device(state, authed.device.id, "meme-copy", COPY_WRITES_PER_MIN) {
        Ok(())
    } else {
        Err(error(StatusCode::TOO_MANY_REQUESTS, "rate limited"))
    }
}

/// Copy writes need the running follower: without a `copy` profile section
/// nothing is copied.
fn copy_on(state: &AppState) -> Result<(), (StatusCode, Json<Value>)> {
    state
        .memecoin
        .copy
        .config()
        .map(|_| ())
        .ok_or_else(copy_off)
}

fn wallet_row(w: &copy_store::Wallet) -> Value {
    let st = &w.stats;
    json!({
        "address": w.address,
        "source": w.source.as_str(),
        "status": w.status.as_str(),
        "disabled_by_owner": w.disabled_by_owner,
        "drop_reason": w.drop_reason.map(onchain_copy::DropReason::as_str),
        "score": st.score.map(money),
        "round_trips": st.round_trips,
        "mints": st.mints,
        "active_days": st.active_days,
        "median_hold_secs": st.median_hold_secs,
        "median_return_bps": st.median_return_bps,
        "median_lateness_bps": st.median_lateness_bps,
        "shadow_signals": st.shadow_signals,
        "net_pnl_usd": st.net_pnl_usd.map(money),
        "max_drawdown_usd": st.max_drawdown_usd.map(money),
        "profit_factor": st.profit_factor.map(money),
        "losing_streak": st.losing_streak,
        "last_trade_at": st.last_trade_at.map(ts),
        "scored_at": st.scored_at.map(ts),
        "changed_at": ts(w.changed_at),
        "changed_by": w.changed_by,
    })
}

fn signal_row(s: &copy_store::Signal) -> Value {
    let (outcome, skip_reason, trip_id) = match &s.outcome {
        copy_store::Outcome::Entered { trip_id } => ("entered", None, Some(trip_id.as_str())),
        copy_store::Outcome::Shadow => ("shadow", None, None),
        copy_store::Outcome::Skipped(reason) => ("skipped", Some(reason.as_str()), None),
    };
    json!({
        "id": s.id,
        "wallet": s.wallet,
        "mint": s.mint,
        "side": match s.side {
            onchain_copy::Side::Buy => "buy",
            onchain_copy::Side::Sell => "sell",
        },
        "leader_at": ts(s.leader_at),
        "detected_at": ts(s.detected_at),
        "fill_at": s.fill_at.map(ts),
        "leader_price_usd": money(s.leader_price_usd),
        "our_price_usd": s.our_price_usd.map(money),
        "lateness_bps": s.lateness_bps,
        "outcome": outcome,
        "skip_reason": skip_reason,
        "trip_id": trip_id,
        "strategy_version": s.strategy_version,
    })
}

/// The newest `limit` signals, of `wallet` alone when given, newest first.
async fn newest_signals(
    state: &AppState,
    wallet: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, (StatusCode, Json<Value>)> {
    let since =
        OffsetDateTime::now_utc() - time::Duration::days(copy_store::SIGNAL_RETENTION_DAYS.into());
    let signals = bounded(copy_store::list_signals(&state.db, wallet, since, limit)).await?;
    Ok(signals.iter().rev().map(signal_row).collect())
}

async fn find_wallet(
    state: &AppState,
    address: &str,
) -> Result<copy_store::Wallet, (StatusCode, Json<Value>)> {
    bounded(copy_store::wallet(&state.db, address))
        .await?
        .ok_or_else(no_wallet)
}

/// Every copy wallet (dropped ones last, newest first) with the thresholds
/// the code applies, so apps hard-code none of them, and the day's RPC
/// budget.
pub(crate) async fn copy_wallets(_authed: Authed, State(state): State<AppState>) -> ApiResult {
    let mut wallets = bounded(copy_store::list_wallets(&state.db)).await?;
    let room = copy_store::MAX_WALLETS.saturating_sub(wallets.len());
    if room > 0 {
        wallets.extend(bounded(copy_store::list_dropped(&state.db, room)).await?);
    }
    let config = state.memecoin.copy.config();
    let mut gates = config.map_or_else(onchain_copy::GateRules::default, |c| c.gates);
    if config.is_some() {
        // As raised by Claude's review; the profile's if that cannot be read.
        gates = crate::memecoin::copy::gates(&state.db, gates)
            .await
            .unwrap_or(gates);
    }
    let budget = config.and_then(|c| {
        let mut budget = c.budget.lock().ok()?;
        let throttled = budget.throttled(OffsetDateTime::now_utc());
        Some(json!({
            "used": budget.used(),
            "limit": budget.limit(),
            "throttled": throttled,
        }))
    });
    Ok(Json(json!({
        "enabled": config.is_some(),
        "insider_gate_evaluated": INSIDER_GATE_EVALUATED,
        "budget": budget,
        "thresholds": {
            "min_leader_hold_secs": gates
                .min_leader_hold
                .whole_seconds()
                .max(onchain_copy::MIN_LEADER_HOLD_SECS as i64),
            "probation": {
                "min_shadow_signals": onchain_copy::MIN_SHADOW_SIGNALS,
                "median_return_above_bps": 0,
                "max_median_lateness_bps": onchain_copy::MAX_MEDIAN_LATENESS_BPS,
            },
            "drop": {
                "drawdown_usd": config.map(|c| {
                    money(onchain_copy::DRAWDOWN_POSITIONS.saturating_mul(c.max_position_usd))
                }),
                "losing_streak": onchain_copy::MAX_LOSING_STREAK,
                "rugged_mints": onchain_copy::MAX_RUGGED_MINTS,
                "front_runs": onchain_copy::MAX_FRONT_RUNS,
                "front_run_window_secs": onchain_copy::FRONT_RUN_WINDOW.whole_seconds(),
                "too_fast_window_days": onchain_copy::TOO_FAST_WINDOW.whole_days(),
                "dormant_after_days": onchain_copy::DORMANT_AFTER.whole_days(),
                "inactive_after_days": onchain_copy::INACTIVE_AFTER.whole_days(),
                "cluster_same_slot_buys": onchain_copy::MIN_CLUSTER_HITS,
            },
        },
        "wallets": wallets.iter().map(wallet_row).collect::<Vec<_>>(),
    })))
}

/// One copy wallet with its newest signals.
pub(crate) async fn copy_wallet(
    _authed: Authed,
    State(state): State<AppState>,
    Path(address): Path<String>,
) -> ApiResult {
    wallet_address(&address)?;
    let wallet = find_wallet(&state, &address).await?;
    let mut body = wallet_row(&wallet);
    body["signals"] = newest_signals(&state, Some(&address), WALLET_SIGNALS)
        .await?
        .into();
    Ok(Json(body))
}

/// Copy signals of every wallet, newest first.
pub(crate) async fn copy_signals(
    _authed: Authed,
    State(state): State<AppState>,
    Query(query): Query<LimitQuery>,
) -> ApiResult {
    let limit = match query.limit {
        None => DEFAULT_SIGNALS,
        Some(limit) if (1..=MAX_SIGNALS_LISTED).contains(&limit) => limit,
        Some(_) => return Err(bad_request("limit must be 1 to 200")),
    };
    Ok(Json(json!({
        "signals": newest_signals(&state, None, limit).await?,
    })))
}

/// Stop copying a wallet at once: no signature, the owner's session
/// suffices, and copy need not be on (a kill switch is never refused). Its
/// held positions keep exiting. Audited.
pub(crate) async fn copy_wallet_disable(
    authed: Authed,
    State(state): State<AppState>,
    Path(address): Path<String>,
) -> ApiResult {
    wallet_address(&address)?;
    copy_throttle(&state, &authed)?;
    let copy = &state.memecoin.copy;
    let device = authed.device.id.to_string();
    // One owner write at a time, so an enable cannot clear the memory
    // between this write's database and memory updates.
    let write = copy.owner_writes.lock().await;
    // In memory first, so its entries stop at once, even when the database
    // cannot be reached.
    copy.disable_now(&address);
    let changed = bounded(copy_store::set_owner_disabled(
        &state.db, &address, true, &device,
    ))
    .await;
    if matches!(changed, Ok(false)) {
        copy.clear_disabled(&address);
    }
    drop(write);
    let outcome = match &changed {
        Ok(true) => "disabled",
        Ok(false) => "not_found",
        Err(_) => "disabled_unpersisted",
    };
    record_security_event(
        &state,
        Some(authed.device.id),
        "memecoin.copy_wallet.disable",
        outcome,
        Some(&address),
    )
    .await;
    if !changed? {
        return Err(no_wallet());
    }
    announce(Some(&state.realtime), Event::MemeCopyWalletChanged {});
    Ok(Json(
        json!({ "address": address, "disabled_by_owner": true }),
    ))
}

/// A single-use challenge for enabling a wallet the owner disabled. Only a
/// device that can approve may ask for one.
pub(crate) async fn copy_wallet_enable_challenge(
    authed: Authed,
    State(state): State<AppState>,
    Path(address): Path<String>,
) -> ApiResult {
    wallet_address(&address)?;
    copy_throttle(&state, &authed)?;
    copy_on(&state)?;
    if !identity::surreal::APPROVER_PLATFORMS.contains(&authed.device.platform.as_str()) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "this device cannot approve a copy wallet enable",
        ));
    }
    if !find_wallet(&state, &address).await?.disabled_by_owner {
        return Err(error(
            StatusCode::CONFLICT,
            "copy wallet is not disabled by the owner",
        ));
    }
    let mut nonce = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);
    let now = OffsetDateTime::now_utc();
    let challenge = EnableChallenge {
        strategy_id: address.clone(),
        version: 0,
        config_sha256: [0; 32],
        nonce,
        expires_at: now + ENABLE_CHALLENGE_TTL,
    };
    let body = json!({
        "address": address,
        "nonce": hex::encode(nonce),
        "expires_at": ts(challenge.expires_at),
        "message": jarvis_client_core::MEME_COPY_WALLET_ENABLE_MESSAGE_V1,
    });
    let issued = state
        .memecoin
        .copy
        .enable_challenges
        .lock()
        .map(|mut open| open.issue(authed.device.id, challenge, now))
        .unwrap_or(false);
    record_security_event(
        &state,
        Some(authed.device.id),
        "memecoin.copy_wallet.enable_challenge",
        if issued { "issued" } else { "refused" },
        Some(&address),
    )
    .await;
    if !issued {
        return Err(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many open enable challenges",
        ));
    }
    Ok(Json(body))
}

/// Clear the owner's disable of a wallet with the owner's device signature
/// over `meme_copy_wallet_enable_message` for the device's open challenge.
/// A followed or probation wallet starts probation over (shadow only, its
/// shadow count reset), so it copies again only once it passes probation
/// anew; any other status stays. The challenge is used up by this call,
/// whatever its outcome. Audited.
pub(crate) async fn copy_wallet_enable(
    authed: Authed,
    State(state): State<AppState>,
    Path(address): Path<String>,
    Json(req): Json<EnableReq>,
) -> ApiResult {
    wallet_address(&address)?;
    copy_throttle(&state, &authed)?;
    copy_on(&state)?;
    if !validation::is_hex_of_len(&req.signature, validation::ED25519_SIGNATURE_HEX_LEN) {
        return Err(bad_request("invalid signature"));
    }
    let signature = hex::decode(&req.signature).map_err(|_| bad_request("invalid signature"))?;
    let now = OffsetDateTime::now_utc();
    let challenge = state
        .memecoin
        .copy
        .enable_challenges
        .lock()
        .ok()
        .and_then(|mut open| open.take(authed.device.id, &address, now));
    let audit = |outcome: &'static str| {
        record_security_event(
            &state,
            Some(authed.device.id),
            "memecoin.copy_wallet.enable",
            outcome,
            Some(&address),
        )
    };
    let Some(challenge) = challenge else {
        audit("no_challenge").await;
        return Err(error(
            StatusCode::CONFLICT,
            "no open enable challenge; request a new one",
        ));
    };
    let message = jarvis_client_core::meme_copy_wallet_enable_message(
        &address,
        &challenge.nonce,
        authed.device.id,
    )
    .map_err(|_| bad_request("invalid wallet address"))?;
    let verified = identity::verify_device_signature(
        &state.db,
        authed.user.id,
        authed.device.id,
        &message,
        &signature,
    )
    .await;
    if verified.is_err() {
        audit("denied").await;
        return Err(unauthorized());
    }
    let device = authed.device.id.to_string();
    let copy = &state.memecoin.copy;
    let write = copy.owner_writes.lock().await;
    let enabled = bounded(copy_store::owner_enable(&state.db, &address, &device)).await;
    if matches!(enabled, Ok(true)) {
        // Shadowed before it can trade again, until the follower has read
        // its new status.
        copy.reprobation(&address);
        copy.clear_disabled(&address);
    }
    drop(write);
    match enabled {
        Err(failure) => {
            audit("store_failed").await;
            return Err(failure);
        }
        Ok(false) => {
            audit("not_found").await;
            return Err(no_wallet());
        }
        Ok(true) => {}
    }
    audit("enabled").await;
    announce(Some(&state.realtime), Event::MemeCopyWalletChanged {});
    Ok(Json(
        json!({ "address": address, "disabled_by_owner": false }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meme_candidate_cursor_round_trips() {
        let at = OffsetDateTime::from_unix_timestamp_nanos(1_764_000_000_123_456_789).unwrap();
        let id = "019abcde-0123-7def-8000-0123456789ab";
        let cursor = encode_cursor(at, id);
        assert!(cursor.len() <= MAX_CURSOR);
        assert!(cursor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.'));
        assert_eq!(decode_cursor(&cursor), Some((at, id.to_string())));
    }

    #[test]
    fn meme_candidate_cursor_rejects_bad_input() {
        let long = format!("1.{}", "61".repeat(64));
        for bad in [
            "",
            "abc",
            "1",
            "1.",
            ".61",
            "-1.61",
            "+1.61",
            "1.6",
            "1.zz",
            "1.ff",
            "99999999999999999999999999.61",
            long.as_str(),
        ] {
            assert_eq!(decode_cursor(bad), None, "{bad:?}");
        }
    }
}
