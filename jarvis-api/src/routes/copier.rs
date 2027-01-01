//! Signal copier setup for the owner: Discord servers, channels and history
//! through the local ingest, config drafts with their diff and replay, and
//! the signed approval of one version. A draft trades nothing; only an
//! approval, signed by an approver device, activates it. Message text passes
//! through to the caller and is never stored or logged.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};
use time::OffsetDateTime;

use crate::audit::record_security_event;
use crate::copier::config::{self, ApprovalError, ApprovedConfig, Config, SignedApproval};
use crate::copier::ingest::{is_id, History, HistoryMessage, IngestError, Named};
use crate::copier::preview::PreviewRow;
use crate::copier::store::{self, Author, CopierStoreError, StopState};
use crate::copier::Copier;
use crate::error::{bad_request, finish};
use crate::rate_limit::allow_authenticated_device;
use crate::{AppState, Authed};

/// The largest config plus the fields around it, escapes included.
pub(crate) const CONFIG_BODY_LIMIT: usize = 128 * 1024;
pub(crate) const APPROVE_BODY_LIMIT: usize = 4 * 1024;
const DB_TIMEOUT: Duration = Duration::from_secs(10);
const VERSIONS_LISTED: usize = 20;
const HISTORY_DAYS: [u32; 3] = [7, 30, 60];
/// Config errors quote the owner's own document; the app shows this much.
const MAX_ERROR_CHARS: usize = 500;
/// Requests per device and minute.
const WRITES_PER_MIN: u32 = 30;
const LISTS_PER_MIN: u32 = 30;
const SCANS_PER_MIN: u32 = 6;

pub(crate) mod trading;

type Failure = (StatusCode, Json<Value>);
type ApiResult<T = Value> = Result<Json<T>, Failure>;

fn error(status: StatusCode, message: &str) -> Failure {
    (status, Json(json!({ "error": message })))
}

fn unavailable() -> Failure {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "the signal copier is unavailable",
    )
}

fn enabled(state: &AppState) -> Result<Arc<Copier>, Failure> {
    state
        .copier
        .clone()
        .ok_or_else(|| error(StatusCode::NOT_IMPLEMENTED, "the signal copier is off"))
}

fn throttle(state: &AppState, authed: &Authed, kind: &str, per_min: u32) -> Result<(), Failure> {
    if allow_authenticated_device(state, authed.device.id, kind, per_min) {
        Ok(())
    } else {
        Err(error(StatusCode::TOO_MANY_REQUESTS, "rate limited"))
    }
}

fn discord_id(id: &str) -> Result<(), Failure> {
    if is_id(id) {
        Ok(())
    } else {
        Err(bad_request("invalid Discord id"))
    }
}

fn days(days: u32) -> Result<(), Failure> {
    if HISTORY_DAYS.contains(&days) {
        Ok(())
    } else {
        Err(bad_request("days must be 7, 30 or 60"))
    }
}

/// The app shows the text of a 4xx, and of 404 only that the route is not
/// there, so what the owner can act on is a 409, 422 or 429.
fn ingest_failure(failure: IngestError) -> Failure {
    let (status, text) = match failure {
        IngestError::NoCredentials => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "the signal ingest has no usable Discord token",
        ),
        IngestError::SessionRefused => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Discord refused the ingest's session",
        ),
        IngestError::Forbidden => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "the Discord account cannot read this",
        ),
        IngestError::NotFound => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Discord does not know this server or channel",
        ),
        IngestError::Busy => (
            StatusCode::TOO_MANY_REQUESTS,
            "another scan is running; try again in a minute",
        ),
        IngestError::RateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            "Discord asks to wait; try again later",
        ),
        IngestError::Timeout => (StatusCode::GATEWAY_TIMEOUT, "Discord took too long"),
        IngestError::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the signal ingest is unavailable",
        ),
    };
    error(status, text)
}

fn store_failure(failure: CopierStoreError) -> Failure {
    match failure {
        CopierStoreError::NotFound => error(StatusCode::NOT_FOUND, "no such channel or version"),
        CopierStoreError::Full => error(
            StatusCode::CONFLICT,
            "the limit of 32 channels or 500 versions per channel is reached",
        ),
        CopierStoreError::Conflict => error(
            StatusCode::CONFLICT,
            "the channel changed; reload it and try again",
        ),
        CopierStoreError::Replayed => error(StatusCode::CONFLICT, "this approval was already used"),
        CopierStoreError::Database(_) | CopierStoreError::InvalidData => {
            tracing::warn!(error = %failure, "copier store failed");
            unavailable()
        }
    }
}

fn approval_failure(failure: ApprovalError) -> Failure {
    match failure {
        ApprovalError::Invalid => bad_request("invalid approval"),
        ApprovalError::Expired => error(
            StatusCode::CONFLICT,
            "the approval has expired; approve again",
        ),
        ApprovalError::Denied | ApprovalError::Revoked => error(
            StatusCode::FORBIDDEN,
            "the signature was refused, or this device cannot approve",
        ),
        ApprovalError::Config => error(
            StatusCode::CONFLICT,
            "this version no longer passes the checks; save a new one",
        ),
        ApprovalError::Unavailable => unavailable(),
        ApprovalError::Store(failure) => store_failure(failure),
    }
}

async fn bounded<T, E>(
    future: impl Future<Output = Result<T, E>>,
    failure: impl FnOnce(E) -> Failure,
) -> Result<T, Failure> {
    match tokio::time::timeout(DB_TIMEOUT, future).await {
        Ok(result) => result.map_err(failure),
        Err(_) => Err(unavailable()),
    }
}

fn parse_config(raw: &RawValue) -> Result<Config, Failure> {
    Config::parse(raw.get())
        .map_err(|e| bad_request(&e.chars().take(MAX_ERROR_CHARS).collect::<String>()))
}

fn ms(at: OffsetDateTime) -> i64 {
    at.unix_timestamp() * 1000 + i64::from(at.millisecond())
}

#[derive(Serialize)]
pub(crate) struct Guilds {
    guilds: Vec<Named>,
}

pub(crate) async fn guilds(authed: Authed, State(state): State<AppState>) -> ApiResult<Guilds> {
    let copier = enabled(&state)?;
    throttle(&state, &authed, "copier-list", LISTS_PER_MIN)?;
    let guilds = copier.ingest.guilds().await.map_err(ingest_failure)?;
    Ok(Json(Guilds { guilds }))
}

#[derive(Serialize)]
pub(crate) struct GuildChannels {
    channels: Vec<Named>,
}

pub(crate) async fn guild_channels(
    authed: Authed,
    State(state): State<AppState>,
    Path(guild): Path<String>,
) -> ApiResult<GuildChannels> {
    let copier = enabled(&state)?;
    discord_id(&guild)?;
    throttle(&state, &authed, "copier-list", LISTS_PER_MIN)?;
    let channels = copier
        .ingest
        .channels(&guild)
        .await
        .map_err(ingest_failure)?;
    Ok(Json(GuildChannels { channels }))
}

/// `approval_valid` is checked again on every call: hash and signature,
/// against the device's current key. `stop_unconfirmed`: the owner stopped the
/// channel and that could not be stored. Core sends no entry of it until it
/// restarts, so the owner has to stop it again.
async fn channel_row(
    state: &AppState,
    copier: &Copier,
    channel: &store::Channel,
) -> Result<Value, Failure> {
    let latest = bounded(
        store::versions(&state.db, &channel.id, None, 1),
        store_failure,
    )
    .await?;
    let valid = match channel.active_version {
        None => false,
        Some(version) => {
            let load = ApprovedConfig::load(&state.db, &channel.id);
            match tokio::time::timeout(DB_TIMEOUT, load).await {
                Ok(Ok(active)) => active.is_some_and(|active| active.version() == version),
                Ok(Err(error)) if error.is_unavailable() => return Err(unavailable()),
                Ok(Err(error)) => {
                    tracing::warn!(?error, "the active copier config is not approved");
                    false
                }
                Err(_) => return Err(unavailable()),
            }
        }
    };
    Ok(json!({
        "id": channel.id,
        "guild_id": channel.guild_id,
        "guild_name": null,
        "name": channel.name,
        "active_version": channel.active_version,
        "latest_version": latest.first().map(|v| v.version),
        "approval_valid": valid,
        "stop_unconfirmed": channel.active_version.is_some() && copier.gate.is_stopped(&channel.id),
    }))
}

async fn find_channel(state: &AppState, id: &str) -> Result<Option<store::Channel>, Failure> {
    bounded(store::channel(&state.db, id), store_failure).await
}

pub(crate) async fn channels(_authed: Authed, State(state): State<AppState>) -> ApiResult {
    let copier = enabled(&state)?;
    let mut rows = Vec::new();
    for channel in bounded(store::channels(&state.db), store_failure).await? {
        rows.push(channel_row(&state, &copier, &channel).await?);
    }
    Ok(Json(json!({ "channels": rows })))
}

#[derive(Serialize)]
pub(crate) struct ChannelDetail {
    channel: Value,
    versions: Vec<VersionRow>,
}

#[derive(Serialize)]
struct VersionRow {
    version: u32,
    author: Author,
    created_at_ms: i64,
    config_sha256: String,
    /// The stored bytes, unchanged: `config_sha256` is their hash, so a
    /// device can hash what it shows before it signs.
    config: Box<RawValue>,
    /// Against the active version; `None` when there is none.
    diff: Option<Vec<Value>>,
}

pub(crate) async fn channel(
    _authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<ChannelDetail> {
    let copier = enabled(&state)?;
    discord_id(&id)?;
    let channel = find_channel(&state, &id)
        .await?
        .ok_or_else(|| store_failure(CopierStoreError::NotFound))?;
    let document = |version| {
        let read = store::config(&state.db, &id, version);
        async {
            bounded(read, store_failure)
                .await?
                .ok_or_else(|| store_failure(CopierStoreError::InvalidData))
        }
    };
    let value = |json: &str| {
        serde_json::from_str::<Value>(json)
            .map_err(|_| store_failure(CopierStoreError::InvalidData))
    };
    let active = match channel.active_version {
        None => None,
        Some(version) => Some(value(&document(version).await?.config)?),
    };
    let listed = store::versions(&state.db, &id, channel.active_version, VERSIONS_LISTED);
    let mut versions = Vec::with_capacity(VERSIONS_LISTED);
    for listed in bounded(listed, store_failure).await? {
        let config = document(listed.version).await?.config;
        let diff = match &active {
            None => None,
            Some(active) => Some(config::diff(active, &value(&config)?)),
        };
        versions.push(VersionRow {
            version: listed.version,
            author: listed.author,
            created_at_ms: ms(listed.created_at),
            config_sha256: listed.config_sha256,
            config: RawValue::from_string(config)
                .map_err(|_| store_failure(CopierStoreError::InvalidData))?,
            diff,
        });
    }
    Ok(Json(ChannelDetail {
        channel: channel_row(&state, &copier, &channel).await?,
        versions,
    }))
}

#[derive(Deserialize)]
pub(crate) struct HistoryQuery {
    days: u32,
}

#[derive(Serialize)]
pub(crate) struct Messages<T> {
    messages: Vec<T>,
    complete: bool,
}

pub(crate) async fn history(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> ApiResult<Messages<HistoryMessage>> {
    let copier = enabled(&state)?;
    discord_id(&id)?;
    days(query.days)?;
    throttle(&state, &authed, "copier-scan", SCANS_PER_MIN)?;
    let History { messages, complete } = copier
        .history(&id, query.days)
        .await
        .map_err(ingest_failure)?;
    Ok(Json(Messages { messages, complete }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreviewReq {
    days: u32,
    config: Box<RawValue>,
}

/// Replay a config over the channel's history. Stores nothing.
pub(crate) async fn preview(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<PreviewReq>,
) -> ApiResult<Messages<PreviewRow>> {
    let copier = enabled(&state)?;
    discord_id(&id)?;
    days(req.days)?;
    throttle(&state, &authed, "copier-scan", SCANS_PER_MIN)?;
    let config = parse_config(&req.config)?;
    let (messages, complete) = copier
        .preview(&id, req.days, config)
        .await
        .map_err(ingest_failure)?;
    Ok(Json(Messages { messages, complete }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VersionReq {
    guild_id: String,
    config: Box<RawValue>,
}

/// Store a draft. The first one adds the channel, whose name and server come
/// from Discord, not from the caller.
pub(crate) async fn create_version(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<VersionReq>,
) -> ApiResult {
    let copier = enabled(&state)?;
    discord_id(&id)?;
    discord_id(&req.guild_id)?;
    throttle(&state, &authed, "copier-write", WRITES_PER_MIN)?;
    let config = parse_config(&req.config)?
        .canonical()
        .map_err(|e| bad_request(&e))?;
    let (name, parent_version) = match find_channel(&state, &id).await? {
        Some(known) if known.guild_id != req.guild_id => {
            return Err(error(
                StatusCode::CONFLICT,
                "this channel belongs to another server",
            ));
        }
        Some(known) => (known.name, known.active_version),
        None => {
            let listed = copier
                .ingest
                .channels(&req.guild_id)
                .await
                .map_err(ingest_failure)?;
            let found = listed.into_iter().find(|channel| channel.id == id);
            let name = found
                .ok_or_else(|| ingest_failure(IngestError::NotFound))?
                .name;
            (name, None)
        }
    };
    let draft = store::Draft {
        channel_id: id.clone(),
        guild_id: req.guild_id,
        name,
        parent_version,
        author: Author::Owner,
        config,
        changed_by: authed.device.id.to_string(),
    };
    let version = bounded(store::insert_version(&state.db, &draft), store_failure).await?;
    audit(
        &state,
        &authed,
        "copier.config.draft",
        "saved",
        &id,
        version,
    )
    .await;
    Ok(Json(json!({ "version": version })))
}

async fn audit(
    state: &AppState,
    authed: &Authed,
    event: &str,
    outcome: &str,
    channel: &str,
    version: u32,
) {
    let detail = format!("{channel}:{version}");
    record_security_event(state, Some(authed.device.id), event, outcome, Some(&detail)).await;
}

/// Activate the version that this session's device signed for.
pub(crate) async fn approve(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<SignedApproval>,
) -> ApiResult {
    finish(approve_to_the_end(authed, state, id, req)).await
}

async fn approve_to_the_end(
    authed: Authed,
    state: AppState,
    id: String,
    req: SignedApproval,
) -> ApiResult {
    let copier = enabled(&state)?;
    discord_id(&id)?;
    throttle(&state, &authed, "copier-write", WRITES_PER_MIN)?;
    let stops = copier.gate.stops_of(&id);
    let gate = copier.gate.enter().await.ok_or_else(unavailable)?;
    // Only with a broker: without one Core cannot send an entry.
    if state.copier_broker.is_some() && !stop_is_done(&state, &copier, &id).await? {
        drop(gate);
        let (event, version) = ("copier.config.approve", req.version());
        audit(&state, &authed, event, "stop_pending", &id, version).await;
        let (status, Json(mut body)) = error(
            StatusCode::CONFLICT,
            "the last stop is not finished: the broker has not confirmed that every entry order \
             of this channel is gone. Try again when the status no longer lists the stop",
        );
        // The app tells it from the other refusals by this.
        body["code"] = "stop_pending".into();
        return Err((status, Json(body)));
    }
    let approved = config::approve(
        &state.db,
        authed.user.id,
        authed.device.id,
        &id,
        &req,
        OffsetDateTime::now_utc(),
    );
    let approved = tokio::time::timeout(DB_TIMEOUT, approved).await;
    // After a timeout it may have been stored. A channel that was stopped then
    // stays so in memory, until an approval that is surely stored.
    let overtaken = matches!(approved, Ok(Ok(()))) && !copier.gate.allow(&id, stops);
    if overtaken {
        // The stop may have given up waiting for the gate, so its write can be
        // from before this approval. Memory refuses entries in any case.
        let device = authed.device.id.to_string();
        let stop = store::deactivate(&state.db, &id, &device);
        if !matches!(tokio::time::timeout(DB_TIMEOUT, stop).await, Ok(Ok(()))) {
            tracing::error!("a stopped copier channel is active in the database");
        }
    }
    drop(gate);
    copier.channels_changed();
    let outcome = match &approved {
        Ok(Ok(())) if overtaken => "stopped_meanwhile",
        Ok(Ok(())) => "approved",
        Ok(Err(ApprovalError::Denied | ApprovalError::Revoked)) => "denied",
        Ok(Err(ApprovalError::Unavailable | ApprovalError::Store(_))) => "not_stored",
        Ok(Err(_)) => "refused",
        Err(_) => "timeout",
    };
    let version = req.version();
    audit(
        &state,
        &authed,
        "copier.config.approve",
        outcome,
        &id,
        version,
    )
    .await;
    approved
        .map_err(|_| unavailable())?
        .map_err(approval_failure)?;
    if overtaken {
        return Err(error(
            StatusCode::CONFLICT,
            "the channel was stopped while this approval was waiting, so it stays stopped",
        ));
    }
    Ok(Json(json!({
        "status": "active", "channel_id": id, "version": version,
    })))
}

const ENVIRONMENTS: [store::Environment; 2] = [
    store::Environment::Simulation,
    store::Environment::Production,
];

/// Whether a stopped channel has nothing left that could still open or rest.
/// One that is active was not stopped.
async fn stop_is_done(state: &AppState, copier: &Copier, id: &str) -> Result<bool, Failure> {
    let active = find_channel(state, id)
        .await?
        .is_some_and(|channel| channel.active_version.is_some());
    if active && !copier.gate.is_stopped(id) {
        return Ok(true);
    }
    let open = bounded(store::open_dispatches(&state.db, Some(id)), store_failure).await?;
    Ok(ENVIRONMENTS
        .iter()
        .all(|&environment| StopState::of(&open, environment).resting_entries_cancelled))
}

/// How far the stop of a channel has got, per environment. `None`: it cannot
/// be told.
fn stop_report(open: Option<&[store::Dispatch]>) -> Value {
    let [simulation, production] = ENVIRONMENTS.map(|environment| match open {
        Some(open) => json!(StopState::of(open, environment)),
        None => Value::Null,
    });
    json!({ "simulation": simulation, "production": production })
}

/// Stop new entries from a channel. No signature: it only reduces risk. Its
/// versions stay, and activating one again needs a new approval. It never
/// waits for the broker: the answer says what may still open or rest.
pub(crate) async fn deactivate(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult {
    finish(deactivate_to_the_end(authed, state, id)).await
}

async fn deactivate_to_the_end(authed: Authed, state: AppState, id: String) -> ApiResult {
    let copier = enabled(&state)?;
    discord_id(&id)?;
    throttle(&state, &authed, "copier-write", WRITES_PER_MIN)?;
    let device = authed.device.id.to_string();
    let gate = copier.gate.stop(&id).await;
    let write = store::deactivate(&state.db, &id, &device);
    let stopped = match tokio::time::timeout(DB_TIMEOUT, write).await {
        Ok(Ok(())) if gate.is_some() => Ok(()),
        Ok(Err(CopierStoreError::NotFound)) => {
            copier.gate.forget(&id);
            Err(store_failure(CopierStoreError::NotFound))
        }
        _ => Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the stop could not be confirmed. Core sends no new entries of this channel until it \
             restarts: stop again, or halt the copier",
        )),
    };
    drop(gate);
    copier.channels_changed();
    record_security_event(
        &state,
        Some(authed.device.id),
        "copier.channel.deactivate",
        if stopped.is_ok() {
            "inactive"
        } else {
            "failed"
        },
        Some(&id),
    )
    .await;
    stopped?;
    let open = bounded(store::open_dispatches(&state.db, Some(&id)), store_failure).await;
    let mut report = stop_report(open.ok().as_deref());
    report["status"] = "inactive".into();
    report["channel_id"] = id.into();
    Ok(Json(report))
}
