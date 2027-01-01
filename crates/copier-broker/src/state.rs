//! The broker's durable state in its systemd `StateDirectory=` (0700, owned
//! by the broker's own uid; Core can neither read nor write it).
//!
//! Simulation and production run side by side and share nothing: each has
//! its own `state-<environment>.json` (halt switch, one mandate per strategy,
//! single-use approval markers). Every change is one atomic write (temp
//! file, fsync, rename, fsync of the directory), so an approval's marker and
//! the change it allows land together or not at all.
//!
//! Fail closed: a missing, unreadable, oversized, foreign-owned or corrupt
//! file is set aside (`<name>.corrupt`; the first and the latest copy are
//! kept) and that environment starts halted with no mandates. Only a pending
//! flatten is taken over, when the file is JSON that says so. Approvals
//! issued before that fresh start are refused, so losing the markers cannot
//! make a used approval valid again. That cut-off is taken from the system
//! clock, so the unit starts after `time-sync.target`: a clock that is still
//! behind at a reset would move the cut-off back.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
};

use jarvis_copier_risk::{Environment, Mandate};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    ledger::ledger_file,
    signed::{Approval, Grant, MandateGrant, PinnedKeys, ResumeGrant, SignedRequest, Signer},
    BrokerError, HaltReply, HaltState, StrategyId, StrategyStatus, MAX_STRATEGIES,
};

pub fn state_file(environment: Environment) -> String {
    format!("state-{}.json", env_name(environment))
}

pub(crate) fn env_name(environment: Environment) -> &'static str {
    match environment {
        Environment::Simulation => "simulation",
        Environment::Production => "production",
    }
}

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_STATE_BYTES: u64 = 1024 * 1024;
/// Approvals live at most five minutes; markers are kept far longer.
pub const MARKER_TTL_MS: u64 = 30 * 86_400_000;
/// Markers of used approvals within [`MARKER_TTL_MS`]. When full, every
/// signed request (Resume, SetMandate) is refused with `state_unavailable`
/// until the oldest marker expires, up to 30 days later; Halt, Tighten and
/// Disable keep working. One approval per user action makes this
/// unreachable in practice: 4096 is over 130 a day for 30 days.
pub const MAX_MARKERS: usize = 4096;
/// Longest mandate lifetime the broker accepts from a signed approval.
pub const MAX_MANDATE_LIFETIME_MS: u64 = 30 * 86_400_000;
const CLOCK_SKEW_MS: u64 = crate::signed::CLOCK_SKEW.whole_milliseconds() as u64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub schema_version: u32,
    pub halt: Halt,
    pub strategies: BTreeMap<StrategyId, StrategyRecord>,
    pub replay: Replay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Halt {
    pub halted: bool,
    /// Unix milliseconds of the last halt or resume. Part of the halt hash,
    /// so a resume approval cannot lift a later halt.
    pub since_ms: u64,
    pub flatten_pending: bool,
    /// Who signed the last resume. Still there while halted only when that
    /// signer is the reason: see [`EnvStore::drop_untrusted`].
    #[serde(default)]
    pub resumed_by: Option<Signer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyRecord {
    pub mandate: Mandate,
    /// Who signed the mandate. Tightening it keeps this.
    #[serde(default)]
    pub signer: Option<Signer>,
    pub enabled: bool,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Replay {
    /// Approvals issued before this instant are refused: the markers before
    /// it are unknown.
    pub since_ms: u64,
    /// Used request ids and when they were used.
    pub used: BTreeMap<Uuid, u64>,
}

impl State {
    fn fresh(now_ms: u64) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            halt: Halt {
                halted: true,
                since_ms: now_ms,
                flatten_pending: false,
                resumed_by: None,
            },
            strategies: BTreeMap::new(),
            // Verification accepts approvals issued up to the clock skew in
            // the future; one used just before the reset may carry such a
            // time and must not pass.
            replay: Replay {
                since_ms: now_ms.saturating_add(CLOCK_SKEW_MS),
                used: BTreeMap::new(),
            },
        }
    }

    fn is_valid(&self, environment: Environment) -> bool {
        self.schema_version == SCHEMA_VERSION
            && self.strategies.len() <= MAX_STRATEGIES
            && self.replay.used.len() <= MAX_MARKERS
            && self.strategies.values().all(|record| {
                record.mandate.environment == environment && record.mandate.validate().is_ok()
            })
    }

    pub fn halt_sha256(&self) -> [u8; 32] {
        sha256_json(&self.halt)
    }
}

/// Hash of a strategy's record, or of nothing for an unknown strategy.
pub fn record_sha256(record: Option<&StrategyRecord>) -> [u8; 32] {
    match record {
        Some(record) => sha256_json(record),
        None => Sha256::digest(b"").into(),
    }
}

fn sha256_json(value: &impl Serialize) -> [u8; 32] {
    // Serializing these plain structs cannot fail.
    Sha256::digest(serde_json::to_vec(value).unwrap_or_default()).into()
}

pub fn now_ms(now: OffsetDateTime) -> u64 {
    u64::try_from(now.unix_timestamp_nanos() / 1_000_000).unwrap_or(0)
}

/// Both environments' state.
pub struct Store {
    pub simulation: EnvStore,
    pub production: EnvStore,
}

impl Store {
    /// Load both environments, each fresh and halted when its files are not
    /// usable. Fails only when the directory itself is unsafe or a fresh
    /// state cannot be written.
    pub fn open(dir: &Path, owner_uid: u32, now: OffsetDateTime) -> io::Result<Self> {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.uid() != owner_uid || meta.mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "state directory must be a 0700 directory owned by the broker",
            ));
        }
        remove_stale_temp_files(dir);
        Ok(Self {
            simulation: EnvStore::open(dir, owner_uid, Environment::Simulation, now)?,
            production: EnvStore::open(dir, owner_uid, Environment::Production, now)?,
        })
    }

    pub fn env_mut(&mut self, environment: Environment) -> &mut EnvStore {
        match environment {
            Environment::Simulation => &mut self.simulation,
            Environment::Production => &mut self.production,
        }
    }

    /// Halt one environment, or both when `environment` is `None`.
    pub fn halt(
        &mut self,
        environment: Option<Environment>,
        flatten: bool,
        now: OffsetDateTime,
    ) -> HaltReply {
        for env in [Environment::Simulation, Environment::Production] {
            if environment.is_none_or(|target| target == env) {
                self.env_mut(env).halt(flatten, now);
            }
        }
        self.halt_reply()
    }

    /// See [`EnvStore::settle`].
    pub fn settle(&mut self, now: OffsetDateTime) {
        self.simulation.settle(now);
        self.production.settle(now);
    }

    pub fn halt_reply(&self) -> HaltReply {
        HaltReply {
            simulation: self.simulation.halt_state(),
            production: self.production.halt_state(),
        }
    }
}

/// One environment's halt outside the store lock. Order execution reads it
/// immediately before every order. The server raises it as soon as it has
/// read a halt, without waiting for a lock or the disk; the halt is then
/// unsaved until [`EnvStore::settle`] or [`EnvStore::halt`] takes it over.
/// Only a signed Resume lowers it, and never over an unsaved halt.
pub struct HaltSwitch(AtomicU8);

impl HaltSwitch {
    const UP: u8 = 1;
    const UNSAVED: u8 = 2;
    const FLATTEN: u8 = 4;

    fn new(halted: bool) -> Self {
        Self(AtomicU8::new(if halted { Self::UP } else { 0 }))
    }

    pub fn raise(&self, flatten: bool) {
        let flatten = if flatten { Self::FLATTEN } else { 0 };
        let raised = Self::UP | Self::UNSAVED | flatten;
        self.0.fetch_or(raised, Ordering::SeqCst);
    }

    pub fn is_up(&self) -> bool {
        self.state().halted
    }

    fn is_unsaved(&self) -> bool {
        !self.state().persisted
    }

    /// What was raised here; a flatten that the store already has is not in
    /// it.
    pub fn state(&self) -> HaltState {
        let bits = self.0.load(Ordering::SeqCst);
        HaltState {
            halted: bits & Self::UP != 0,
            flatten_pending: bits & Self::FLATTEN != 0,
            persisted: bits & Self::UNSAVED == 0,
            ledger_too_new: false,
        }
    }

    /// The store takes the halt over; true when a flatten was asked with it.
    /// The switch stays up.
    fn take(&self) -> bool {
        self.0.swap(Self::UP, Ordering::SeqCst) & Self::FLATTEN != 0
    }

    /// False, and still up, when a halt is unsaved.
    fn lower(&self) -> bool {
        let lower = |bits| (bits & Self::UNSAVED == 0).then_some(0);
        let lowered = self
            .0
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, lower);
        lowered.is_ok()
    }
}

/// One environment's halt switch, mandates and approval markers.
pub struct EnvStore {
    dir: PathBuf,
    environment: Environment,
    state: State,
    reset: bool,
    /// The last halt is held in memory only: its write failed.
    halt_unpersisted: bool,
    /// Without a list of trusted devices nobody can say whether a signer still
    /// counts, so no mandate allows an entry. Nothing is disabled: a list that
    /// can be read again brings them back at the next start.
    signers_unknown: bool,
    halt_switch: Arc<HaltSwitch>,
}

impl EnvStore {
    fn open(
        dir: &Path,
        owner_uid: u32,
        environment: Environment,
        now: OffsetDateTime,
    ) -> io::Result<Self> {
        let state_name = state_file(environment);
        // A first start has nothing to lose, so it is no reset.
        let exists = |name: &str| fs::symlink_metadata(dir.join(name)).is_ok();
        let is_first = !exists(&state_name) && !exists(&ledger_file(environment));
        let raw = load::<serde_json::Value>(dir, &state_name, owner_uid);
        let loaded = raw
            .as_ref()
            .and_then(|raw| State::deserialize(raw).ok())
            .filter(|state| state.is_valid(environment));
        let reset = loaded.is_none() && !is_first;
        let state = match loaded {
            Some(state) => state,
            None => {
                let mut fresh = State::fresh(now_ms(now));
                // The owner asked for it, and it only closes what is open. So
                // it also survives a state that a newer broker wrote.
                if let Some(raw) = &raw {
                    tracing::error!(
                        file = state_name,
                        "copier broker state not usable; starting halted"
                    );
                    fresh.halt.flatten_pending = raw["halt"]["flatten_pending"] == true;
                }
                set_aside(dir, &state_name);
                write_atomic(dir, &state_name, &serde_json::to_vec(&fresh)?)?;
                fresh
            }
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            environment,
            halt_switch: Arc::new(HaltSwitch::new(state.halt.halted)),
            state,
            reset,
            halt_unpersisted: false,
            signers_unknown: false,
        })
    }

    pub fn halt_switch(&self) -> Arc<HaltSwitch> {
        self.halt_switch.clone()
    }

    pub fn environment(&self) -> Environment {
        self.environment
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// The strategy's record while its mandate allows entries.
    pub fn enabled(&self, strategy_id: &StrategyId) -> Option<&StrategyRecord> {
        let record = self.state.strategies.get(strategy_id)?;
        (record.enabled && !self.signers_unknown).then_some(record)
    }

    /// Enabled strategies whose mandate was signed with a key that is not
    /// trusted any more.
    pub fn untrusted(&self, keys: &PinnedKeys) -> Vec<StrategyId> {
        let strategies = self.state.strategies.iter();
        strategies
            .filter(|(_, record)| record.enabled && !keys.trusts(record.signer.as_ref()))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// What was signed with a key that is not trusted any more allows no new
    /// entry: disable those mandates, and halt when the last resume is one.
    /// Nothing is closed.
    pub fn drop_untrusted(&mut self, keys: &PinnedKeys, now: OffsetDateTime) {
        let mut next = self.state.clone();
        for id in self.untrusted(keys) {
            if let Some(record) = next.strategies.get_mut(&id) {
                record.enabled = false;
                record.updated_at_ms = now_ms(now);
            }
        }
        if !next.halt.halted && !keys.trusts(next.halt.resumed_by.as_ref()) {
            next.halt.halted = true;
            next.halt.since_ms = now_ms(now);
            self.halt_switch
                .0
                .fetch_or(HaltSwitch::UP, Ordering::SeqCst);
        }
        if next == self.state {
            return;
        }
        if self.commit(next.clone()).is_err() {
            // Holds in memory, and everything is halted until it is written.
            self.state = next;
            self.halt(false, now);
        }
    }

    pub fn are_signers_unknown(&self) -> bool {
        self.signers_unknown
    }

    /// See [`Self::signers_unknown`].
    pub fn set_signers_unknown(&mut self) {
        self.signers_unknown = true;
    }

    /// Halted because the signer of the last resume is not trusted any more.
    pub fn is_halted_for_signer(&self) -> bool {
        self.state.halt.halted && self.state.halt.resumed_by.is_some()
    }

    /// The state was reset at start, and the owner did not resume since.
    pub fn was_reset(&self) -> bool {
        self.reset
    }

    /// Always accepted. The halt holds in memory even when the write fails;
    /// [`HaltState::persisted`] says whether it was written.
    pub fn halt(&mut self, flatten: bool, now: OffsetDateTime) -> HaltState {
        let flatten = self.halt_switch.take() || flatten;
        self.state.halt = Halt {
            halted: true,
            since_ms: now_ms(now),
            flatten_pending: self.state.halt.flatten_pending || flatten,
            resumed_by: None,
        };
        if self.commit(self.state.clone()).is_err() {
            self.halt_unpersisted = true;
        }
        self.halt_state()
    }

    /// Write a halt that was only raised on the [`HaltSwitch`] so far, or
    /// whose write failed.
    pub fn settle(&mut self, now: OffsetDateTime) {
        if self.halt_switch.is_unsaved() || self.halt_unpersisted {
            self.halt(false, now);
        }
    }

    pub fn resume(
        &mut self,
        signed: &SignedRequest<ResumeGrant>,
        keys: Option<&PinnedKeys>,
        now: OffsetDateTime,
    ) -> Result<HaltState, BrokerError> {
        let keys = keys.ok_or(BrokerError::DeviceNotTrusted)?;
        signed.verify(keys, now)?;
        if signed.operation.environment != self.environment {
            return Err(BrokerError::InvalidApproval);
        }
        // This approval is from before such a halt.
        self.settle(now);
        if signed.expected_state()? != self.state.halt_sha256() {
            return Err(BrokerError::StateChanged);
        }
        if self.state.halt.flatten_pending {
            return Err(BrokerError::FlattenPending);
        }
        let mut next = self.state.clone();
        consume(&mut next, signed, now)?;
        next.halt = Halt {
            halted: false,
            since_ms: now_ms(now),
            flatten_pending: false,
            resumed_by: keys.signer(signed.device_id),
        };
        self.commit(next)?;
        if !self.halt_switch.lower() {
            // Halted again during the write.
            self.settle(now);
            return Err(BrokerError::StateChanged);
        }
        // The owner has started again after it.
        self.reset = false;
        Ok(self.halt_state())
    }

    /// Every copied trade is closed: the flatten asked for by the halt of
    /// `since_ms` is done. A later halt keeps its own pending flatten.
    pub fn flatten_done(&mut self, since_ms: u64) -> Result<(), BrokerError> {
        let mut next = self.state.clone();
        if !next.halt.flatten_pending || next.halt.since_ms != since_ms {
            return Ok(());
        }
        next.halt.flatten_pending = false;
        self.commit(next)
    }

    /// Enable or replace a strategy's mandate. A production mandate needs
    /// `production_enabled` (live switched on and a live client built).
    pub fn set_mandate(
        &mut self,
        signed: &SignedRequest<MandateGrant>,
        keys: Option<&PinnedKeys>,
        production_enabled: bool,
        now: OffsetDateTime,
    ) -> Result<StrategyStatus, BrokerError> {
        let keys = keys.ok_or(BrokerError::DeviceNotTrusted)?;
        signed.verify(keys, now)?;
        let MandateGrant {
            strategy_id,
            mandate,
            ..
        } = &signed.operation;
        let now_ms = now_ms(now);
        if mandate.environment != self.environment
            || mandate.validate().is_err()
            || mandate.expires_at_ms <= now_ms
            || mandate.expires_at_ms - now_ms > MAX_MANDATE_LIFETIME_MS
        {
            return Err(BrokerError::InvalidMandate);
        }
        if mandate.environment == Environment::Production && !production_enabled {
            return Err(BrokerError::EnvironmentNotEnabled);
        }
        let current = self.state.strategies.get(strategy_id);
        if signed.expected_state()? != record_sha256(current) {
            return Err(BrokerError::StateChanged);
        }
        if current.is_none() && self.state.strategies.len() >= MAX_STRATEGIES {
            return Err(BrokerError::TooManyStrategies);
        }
        let mut next = self.state.clone();
        consume(&mut next, signed, now)?;
        let record = StrategyRecord {
            mandate: mandate.clone(),
            signer: keys.signer(signed.device_id),
            enabled: true,
            updated_at_ms: now_ms,
        };
        next.strategies.insert(strategy_id.clone(), record);
        self.commit(next)?;
        self.strategy_status(strategy_id)
    }

    /// Replace a mandate with one whose every limit is equal or stricter.
    pub fn tighten(
        &mut self,
        strategy_id: &StrategyId,
        mandate: &Mandate,
        now: OffsetDateTime,
    ) -> Result<StrategyStatus, BrokerError> {
        let current = self
            .state
            .strategies
            .get(strategy_id)
            .ok_or(BrokerError::UnknownStrategy)?;
        mandate
            .validate()
            .map_err(|_| BrokerError::InvalidMandate)?;
        check_tighter(&current.mandate, mandate).map_err(|_| BrokerError::NotTighter)?;
        let record = StrategyRecord {
            mandate: mandate.clone(),
            signer: current.signer,
            enabled: current.enabled,
            updated_at_ms: now_ms(now),
        };
        let mut next = self.state.clone();
        next.strategies.insert(strategy_id.clone(), record);
        self.commit(next)?;
        self.strategy_status(strategy_id)
    }

    /// Only a newly signed mandate enables the strategy again.
    pub fn disable(
        &mut self,
        strategy_id: &StrategyId,
        now: OffsetDateTime,
    ) -> Result<StrategyStatus, BrokerError> {
        let mut next = self.state.clone();
        let record = next
            .strategies
            .get_mut(strategy_id)
            .ok_or(BrokerError::UnknownStrategy)?;
        record.enabled = false;
        record.updated_at_ms = now_ms(now);
        self.commit(next)?;
        self.strategy_status(strategy_id)
    }

    pub fn strategies(&self) -> Vec<StrategyStatus> {
        self.state
            .strategies
            .iter()
            .map(|(id, record)| status_of(id, record))
            .collect()
    }

    fn strategy_status(&self, id: &StrategyId) -> Result<StrategyStatus, BrokerError> {
        let record = self
            .state
            .strategies
            .get(id)
            .ok_or(BrokerError::UnknownStrategy)?;
        Ok(status_of(id, record))
    }

    pub fn halt_state(&self) -> HaltState {
        let raised = self.halt_switch.state();
        HaltState {
            halted: self.state.halt.halted || raised.halted,
            flatten_pending: self.state.halt.flatten_pending || raised.flatten_pending,
            persisted: !self.halt_unpersisted && raised.persisted,
            ledger_too_new: false,
        }
    }

    fn commit(&mut self, next: State) -> Result<(), BrokerError> {
        let bytes = serde_json::to_vec(&next).map_err(|_| BrokerError::StateUnavailable)?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(BrokerError::StateUnavailable);
        }
        write_atomic(&self.dir, &state_file(self.environment), &bytes).map_err(|error| {
            tracing::error!(%error, "copier broker state write failed");
            BrokerError::StateUnavailable
        })?;
        self.state = next;
        self.halt_unpersisted = false;
        Ok(())
    }
}

fn status_of(id: &StrategyId, record: &StrategyRecord) -> StrategyStatus {
    StrategyStatus {
        id: id.clone(),
        enabled: record.enabled,
        environment: record.mandate.environment,
        expires_at_ms: record.mandate.expires_at_ms,
        mandate_sha256: hex::encode(record_sha256(Some(record))),
        disabled_reason: None,
    }
}

/// Record the approval as used in `next`, pruning markers past their TTL.
fn consume<G: Grant>(
    next: &mut State,
    signed: &SignedRequest<G>,
    now: OffsetDateTime,
) -> Result<(), BrokerError> {
    if now_ms(signed.issued_at) < next.replay.since_ms {
        return Err(BrokerError::ApprovalReplayed);
    }
    let now_ms = now_ms(now);
    let used = &mut next.replay.used;
    used.retain(|_, at| now_ms.saturating_sub(*at) < MARKER_TTL_MS);
    if used.contains_key(&signed.request_id) {
        return Err(BrokerError::ApprovalReplayed);
    }
    if used.len() >= MAX_MARKERS {
        return Err(BrokerError::StateUnavailable);
    }
    used.insert(signed.request_id, now_ms);
    Ok(())
}

/// `Ok` when every limit of `new` is equal to or stricter than in
/// `current`; otherwise the first looser field. The destructuring has no
/// `..`, so a new mandate field cannot be added without a rule here.
pub fn check_tighter(current: &Mandate, new: &Mandate) -> Result<(), &'static str> {
    let Mandate {
        environment,
        expires_at_ms,
        instruments,
        risk_per_trade_pct,
        daily_loss_pct,
        weekly_loss_pct,
        max_open_positions,
        max_trades_per_day,
        max_leverage,
        sl_min_distance_pct,
        sl_max_distance_pct,
        tp_max_distance_pct,
        max_signal_age_ms,
        max_entry_deviation_bps,
        slippage_bps,
        stop_slippage_bps,
        maintenance_margin_pct,
        cooldown_after_losses,
        cooldown_ms,
        strategy,
    } = new;
    let c = current;
    let rules = [
        (*environment == c.environment, "environment"),
        (*expires_at_ms <= c.expires_at_ms, "expires_at_ms"),
        (
            instruments.iter().all(|s| c.instruments.contains(s)),
            "instruments",
        ),
        (
            *risk_per_trade_pct <= c.risk_per_trade_pct,
            "risk_per_trade_pct",
        ),
        (*daily_loss_pct <= c.daily_loss_pct, "daily_loss_pct"),
        (*weekly_loss_pct <= c.weekly_loss_pct, "weekly_loss_pct"),
        (
            *max_open_positions <= c.max_open_positions,
            "max_open_positions",
        ),
        (
            *max_trades_per_day <= c.max_trades_per_day,
            "max_trades_per_day",
        ),
        (*max_leverage <= c.max_leverage, "max_leverage"),
        // A narrower stop band: a closer minimum would size larger positions.
        (
            *sl_min_distance_pct >= c.sl_min_distance_pct,
            "sl_min_distance_pct",
        ),
        (
            *sl_max_distance_pct <= c.sl_max_distance_pct,
            "sl_max_distance_pct",
        ),
        (
            *tp_max_distance_pct <= c.tp_max_distance_pct,
            "tp_max_distance_pct",
        ),
        (
            *max_signal_age_ms <= c.max_signal_age_ms,
            "max_signal_age_ms",
        ),
        (
            *max_entry_deviation_bps <= c.max_entry_deviation_bps,
            "max_entry_deviation_bps",
        ),
        // The entry price cap. Sizing and leverage assume the fill at this
        // cap, so a lower cap keeps both bounds and fills less.
        (*slippage_bps <= c.slippage_bps, "slippage_bps"),
        // The stop-fill budget: a larger one sizes smaller positions and
        // picks lower leverage.
        (
            *stop_slippage_bps >= c.stop_slippage_bps,
            "stop_slippage_bps",
        ),
        // A higher assumed maintenance margin picks lower leverage.
        (
            *maintenance_margin_pct >= c.maintenance_margin_pct,
            "maintenance_margin_pct",
        ),
        (
            *cooldown_after_losses <= c.cooldown_after_losses,
            "cooldown_after_losses",
        ),
        (*cooldown_ms >= c.cooldown_ms, "cooldown_ms"),
        // Entry and exit behaviour, not a limit: changing it needs a signature.
        (*strategy == c.strategy, "strategy"),
    ];
    match rules.into_iter().find(|(ok, _)| !ok) {
        Some((_, field)) => Err(field),
        None => Ok(()),
    }
}

/// `None` for a missing file and for anything unsafe or unparsable, which
/// is then set aside as `<name>.corrupt`.
pub(crate) fn load<T: DeserializeOwned>(dir: &Path, name: &str, owner_uid: u32) -> Option<T> {
    let path = dir.join(name);
    let read = || -> io::Result<T> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != owner_uid
            || meta.mode() & 0o077 != 0
            || meta.len() > MAX_STATE_BYTES
        {
            return Err(io::Error::other("unsafe state file"));
        }
        let mut raw = Vec::new();
        file.take(MAX_STATE_BYTES + 1).read_to_end(&mut raw)?;
        if raw.len() as u64 > MAX_STATE_BYTES {
            return Err(io::Error::other("state file too large"));
        }
        serde_json::from_slice(&raw).map_err(io::Error::other)
    };
    match read() {
        Ok(value) => Some(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::error!(%error, file = name, "copier broker state rejected; starting halted");
            set_aside(dir, name);
            None
        }
    }
}

/// Move a rejected file out of the way and keep it for inspection; best
/// effort. The first copy is never overwritten; a repeated reset replaces
/// only the latest one, so at most two copies are kept.
pub(crate) fn set_aside(dir: &Path, name: &str) {
    let source = dir.join(name);
    if fs::symlink_metadata(&source).is_err() {
        return;
    }
    let first = dir.join(format!("{name}.corrupt"));
    let target = match fs::symlink_metadata(&first) {
        Err(_) => first,
        Ok(_) => {
            let last = dir.join(format!("{name}.corrupt.last"));
            // A rename cannot replace a file with a directory or the reverse.
            let _ = fs::remove_file(&last).or_else(|_| fs::remove_dir(&last));
            last
        }
    };
    if let Err(error) = fs::rename(source, target) {
        tracing::warn!(%error, file = name, "could not set aside a rejected state file");
    }
}

/// Temp file in the same directory, fsync, rename over `name`, fsync the
/// directory: readers see the old or the new content, never a mix.
pub fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let temp = dir.join(format!(".{name}.{}.tmp", Uuid::now_v7()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, dir.join(name))?;
        fs::File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Leftovers of a write interrupted by a crash.
fn remove_stale_temp_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.ends_with(".tmp") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signed::tests::{device, mandate_grant, resign, sign, NO_STATE};
    use rust_decimal::Decimal;
    use std::os::unix::fs::PermissionsExt;

    const DAY_MS: u64 = 86_400_000;
    const STATE_FILE: &str = "state-simulation.json";

    fn dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn uid() -> u32 {
        unsafe { libc::geteuid() }
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
    }

    /// Fresh stores refuse approvals issued within the clock skew of their
    /// start, so tests open them a minute before they sign.
    fn opened() -> OffsetDateTime {
        now() - time::Duration::minutes(1)
    }

    fn open(dir: &Path) -> EnvStore {
        open_env(dir, Environment::Simulation)
    }

    fn open_env(dir: &Path, environment: Environment) -> EnvStore {
        EnvStore::open(dir, uid(), environment, opened()).unwrap()
    }

    fn id(name: &str) -> StrategyId {
        StrategyId::try_from(name.to_string()).unwrap()
    }

    fn resume_grant(store: &EnvStore) -> ResumeGrant {
        ResumeGrant {
            environment: store.environment(),
            expected_state_sha256: hex::encode(store.state().halt_sha256()),
        }
    }

    #[test]
    fn first_start_is_halted_and_written() {
        let dir = dir();
        let store = open(dir.path());
        assert!(store.state().halt.halted);
        assert!(!store.was_reset());
        assert!(store.state().strategies.is_empty());
        let meta = fs::metadata(dir.path().join(STATE_FILE)).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        let again = open(dir.path());
        assert!(!again.was_reset());
        assert_eq!(again.state(), store.state());
        // A state that is gone while there is a ledger was lost.
        fs::remove_file(dir.path().join(STATE_FILE)).unwrap();
        fs::write(dir.path().join("ledger-simulation.json"), b"{}").unwrap();
        let mut store = open(dir.path());
        assert!(store.was_reset());
        // Until the owner resumes; a later halt does not bring it back.
        let (key, device_id, keys) = device();
        let resume = sign(&key, device_id, resume_grant(&store), now());
        assert!(store.resume(&resume, None, now()).is_err() && store.was_reset());
        store.resume(&resume, Some(&keys), now()).unwrap();
        store.halt(false, now());
        assert!(store.state().halt.halted && !store.was_reset());
    }

    #[test]
    fn environments_are_independent() {
        let dir = dir();
        let (key, device_id, keys) = device();
        let mut store = Store::open(dir.path(), uid(), opened()).unwrap();
        for name in ["state-simulation.json", "state-production.json"] {
            assert!(dir.path().join(name).is_file(), "{name}");
        }
        assert!(store.simulation.state().halt.halted && store.production.state().halt.halted);
        // Resuming simulation leaves production halted.
        let resume = sign(&key, device_id, resume_grant(&store.simulation), now());
        store
            .simulation
            .resume(&resume, Some(&keys), now())
            .unwrap();
        let reply = store.halt_reply();
        assert!(!reply.simulation.halted && reply.production.halted);
        // A simulation approval cannot lift the production halt.
        let mut cross = resume_grant(&store.production);
        cross.environment = Environment::Simulation;
        let cross = sign(&key, device_id, cross, now());
        assert_eq!(
            store.production.resume(&cross, Some(&keys), now()),
            Err(BrokerError::InvalidApproval)
        );
        // Halting one environment leaves the other; no environment halts both.
        store.halt(Some(Environment::Production), false, now());
        assert!(!store.simulation.state().halt.halted);
        let reply = store.halt(None, true, now());
        assert!(reply.simulation.halted && reply.simulation.flatten_pending);
        assert!(reply.production.halted && reply.production.flatten_pending);
        // A corrupt production state resets only production.
        let since = store.simulation.state().halt.since_ms;
        store.simulation.flatten_done(since).unwrap();
        let resume = sign(&key, device_id, resume_grant(&store.simulation), now());
        store
            .simulation
            .resume(&resume, Some(&keys), now())
            .unwrap();
        fs::write(dir.path().join("state-production.json"), b"corrupt").unwrap();
        let store = Store::open(dir.path(), uid(), now()).unwrap();
        assert!(store.production.was_reset() && !store.simulation.was_reset());
        assert!(!store.simulation.state().halt.halted);
        // A production mandate in the simulation file is corrupt state.
        let mut state = store.simulation.state().clone();
        state.strategies.insert(
            id("alpha"),
            StrategyRecord {
                mandate: Mandate::with_defaults(
                    Environment::Production,
                    u64::MAX,
                    vec!["BTCUSDT".into()],
                ),
                signer: None,
                enabled: true,
                updated_at_ms: 1,
            },
        );
        write_atomic(dir.path(), STATE_FILE, &serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(Store::open(dir.path(), uid(), now())
            .unwrap()
            .simulation
            .was_reset());
    }

    #[test]
    fn a_kept_corrupt_copy_is_not_overwritten() {
        let dir = dir();
        open(dir.path());
        fs::write(dir.path().join(STATE_FILE), b"first").unwrap();
        open(dir.path());
        fs::write(dir.path().join(STATE_FILE), b"second").unwrap();
        open(dir.path());
        let kept = dir.path().join("state-simulation.json.corrupt");
        assert_eq!(fs::read(kept).unwrap(), b"first");
        let last = dir.path().join("state-simulation.json.corrupt.last");
        assert_eq!(fs::read(&last).unwrap(), b"second");
        // A rejected directory is moved aside too, so a fresh state fits.
        fs::remove_file(dir.path().join(STATE_FILE)).unwrap();
        fs::create_dir(dir.path().join(STATE_FILE)).unwrap();
        let store = open(dir.path());
        assert!(store.was_reset() && store.state().halt.halted);
        assert!(last.is_dir());
    }

    #[test]
    fn corrupt_or_unsafe_state_starts_halted_without_mandates() {
        let (key, device_id, keys) = device();
        let prepare = || {
            let dir = dir();
            let mut store = open(dir.path());
            let grant = mandate_grant(
                "alpha",
                Environment::Simulation,
                now_ms(now()) + DAY_MS,
                NO_STATE,
            );
            store
                .set_mandate(
                    &sign(&key, device_id, grant, now()),
                    Some(&keys),
                    false,
                    now(),
                )
                .unwrap();
            let resume = sign(&key, device_id, resume_grant(&store), now());
            store.resume(&resume, Some(&keys), now()).unwrap();
            assert!(!store.state().halt.halted);
            dir
        };
        type Corrupt = fn(&Path);
        let corruptions: [(&str, Corrupt); 5] = [
            ("truncated", |p| {
                fs::write(p.join(STATE_FILE), b"{\"schema_version\":1").unwrap()
            }),
            ("garbage", |p| {
                fs::write(p.join(STATE_FILE), b"\xff\xfe").unwrap()
            }),
            ("schema", |p| {
                let raw = fs::read_to_string(p.join(STATE_FILE)).unwrap();
                fs::write(
                    p.join(STATE_FILE),
                    raw.replace("\"schema_version\":1", "\"schema_version\":2"),
                )
                .unwrap();
            }),
            ("mode", |p| {
                fs::set_permissions(p.join(STATE_FILE), fs::Permissions::from_mode(0o644)).unwrap()
            }),
            ("symlink", |p| {
                fs::rename(p.join(STATE_FILE), p.join("real.json")).unwrap();
                std::os::unix::fs::symlink(p.join("real.json"), p.join(STATE_FILE)).unwrap();
            }),
        ];
        for (what, corrupt) in corruptions {
            let dir = prepare();
            corrupt(dir.path());
            let store = open(dir.path());
            assert!(store.state().halt.halted, "{what}");
            assert!(store.state().strategies.is_empty(), "{what}");
            assert!(store.was_reset(), "{what}");
            let kept = dir.path().join("state-simulation.json.corrupt");
            assert!(fs::symlink_metadata(kept).is_ok(), "{what}");
        }
        // An oversized file is not even read.
        let dir = prepare();
        let file = fs::File::create(dir.path().join(STATE_FILE)).unwrap();
        file.set_len(MAX_STATE_BYTES + 1).unwrap();
        assert!(open(dir.path()).state().halt.halted);
        assert!(dir.path().join("state-simulation.json.corrupt").exists());
    }

    #[test]
    fn unsafe_state_directory_is_fatal() {
        let dir = dir();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o770)).unwrap();
        assert!(Store::open(dir.path(), uid(), now()).is_err());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(Store::open(dir.path(), uid().wrapping_add(1), now()).is_err());
        assert!(Store::open(&dir.path().join("missing"), uid(), now()).is_err());
        assert!(!dir.path().join(STATE_FILE).exists());
    }

    #[test]
    fn atomic_write_replaces_whole_files_and_leaves_no_temp() {
        let dir = dir();
        write_atomic(dir.path(), "x.json", b"old").unwrap();
        write_atomic(dir.path(), "x.json", b"new").unwrap();
        assert_eq!(fs::read(dir.path().join("x.json")).unwrap(), b"new");
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["x.json"]);
        // A stale temp file from a crash is removed at the next start.
        fs::write(dir.path().join(".state.json.1.tmp"), b"partial").unwrap();
        Store::open(dir.path(), uid(), opened()).unwrap();
        assert!(!dir.path().join(".state.json.1.tmp").exists());
        // A failed write keeps the old file.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let failed = write_atomic(dir.path(), "x.json", b"newer");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        if uid() != 0 {
            assert!(failed.is_err());
            assert_eq!(fs::read(dir.path().join("x.json")).unwrap(), b"new");
        }
    }

    #[test]
    fn halt_persists_and_records_flatten() {
        let dir = dir();
        let mut store = open(dir.path());
        let reply = store.halt(true, now());
        assert!(reply.halted && reply.flatten_pending && reply.persisted);
        let reloaded = open(dir.path());
        assert!(reloaded.state().halt.flatten_pending);
        // A later halt without flatten keeps the pending flatten.
        let mut store = reloaded;
        assert!(store.halt(false, now()).flatten_pending);
    }

    #[test]
    fn resume_waits_for_the_flatten() {
        let dir = dir();
        let (key, device_id, keys) = device();
        let mut store = open(dir.path());
        let switch = store.halt_switch();
        store.halt(true, now());
        let resume = |store: &mut EnvStore| {
            let resume = sign(&key, device_id, resume_grant(store), now());
            store.resume(&resume, Some(&keys), now())
        };
        assert_eq!(resume(&mut store), Err(BrokerError::FlattenPending));
        // A flatten of an earlier halt does not clear a later one.
        let since = store.state().halt.since_ms;
        store.flatten_done(since - 1).unwrap();
        assert!(store.state().halt.flatten_pending);
        store.flatten_done(since).unwrap();
        assert!(switch.is_up());
        assert!(!resume(&mut store).unwrap().halted);
        assert!(!switch.is_up());
    }

    #[test]
    fn a_raised_halt_outlives_an_earlier_approval() {
        let dir = dir();
        let (key, device_id, keys) = device();
        let mut store = open(dir.path());
        let switch = store.halt_switch();
        let early = sign(&key, device_id, resume_grant(&store), now());
        switch.raise(true);
        let unsaved = HaltState {
            halted: true,
            flatten_pending: true,
            persisted: false,
            ledger_too_new: false,
        };
        assert_eq!(store.halt_state(), unsaved);
        // Also when the halt comes during the write of the Resume.
        assert!(!switch.lower() && switch.is_up());
        assert_eq!(
            store.resume(&early, Some(&keys), now()),
            Err(BrokerError::StateChanged)
        );
        let saved = HaltState {
            persisted: true,
            ..unsaved
        };
        assert_eq!(store.halt_state(), saved);
        assert!(switch.is_up());
        assert_eq!(open(dir.path()).halt_state(), saved);
        // Nothing is left to save.
        let since = store.state().halt;
        store.settle(now() + time::Duration::seconds(1));
        assert_eq!(store.state().halt, since);
    }

    #[test]
    fn halt_holds_in_memory_when_the_write_fails() {
        if uid() == 0 {
            return; // root ignores the directory mode
        }
        let dir = dir();
        let (key, device_id, keys) = device();
        let mut store = open(dir.path());
        let resume = sign(&key, device_id, resume_grant(&store), now());
        store.resume(&resume, Some(&keys), now()).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let reply = store.halt(false, now());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            reply,
            HaltState {
                halted: true,
                flatten_pending: false,
                persisted: false,
                ledger_too_new: false,
            }
        );
        assert!(store.state().halt.halted);
        // The watchdog writes it once that works again.
        store.settle(now());
        assert!(store.halt_state().persisted && open(dir.path()).state().halt.halted);
    }

    #[test]
    fn signed_resume_is_single_use_and_bound_to_the_halt_it_lifts() {
        let dir = dir();
        let (key, device_id, keys) = device();
        let mut store = open(dir.path());
        let resume = sign(&key, device_id, resume_grant(&store), now());
        assert_eq!(
            store.resume(&resume, None, now()),
            Err(BrokerError::DeviceNotTrusted)
        );
        assert!(!store.resume(&resume, Some(&keys), now()).unwrap().halted);

        // Replayed after a new halt with the same hash input is refused by
        // the marker; a stale hash is refused before that.
        store.halt(false, opened());
        assert_eq!(
            store.resume(&resume, Some(&keys), now()),
            Err(BrokerError::ApprovalReplayed)
        );
        store.halt(false, now() + time::Duration::seconds(1));
        let stale = sign(
            &key,
            device_id,
            ResumeGrant {
                environment: Environment::Simulation,
                expected_state_sha256: NO_STATE.into(),
            },
            now(),
        );
        assert_eq!(
            store.resume(&stale, Some(&keys), now()),
            Err(BrokerError::StateChanged)
        );
        assert!(store.state().halt.halted);
        // The marker survives a restart: the same request id signed for the
        // current halt is still refused.
        let mut store = open(dir.path());
        let mut replay = resume.clone();
        replay.operation = resume_grant(&store);
        resign(&key, &mut replay);
        assert_eq!(
            store.resume(&replay, Some(&keys), now()),
            Err(BrokerError::ApprovalReplayed)
        );
    }

    #[test]
    fn markers_survive_restart_and_reset_refuses_older_approvals() {
        let dir = dir();
        let (key, device_id, keys) = device();
        let expires = now_ms(now()) + DAY_MS;
        let mut store = open(dir.path());
        let grant = mandate_grant("alpha", Environment::Simulation, expires, NO_STATE);
        let signed = sign(&key, device_id, grant, now());
        store
            .set_mandate(&signed, Some(&keys), false, now())
            .unwrap();
        // Same approval again after a restart (state hash put back by hand
        // would still hit the marker).
        let mut store = open(dir.path());
        assert!(store.state().replay.used.contains_key(&signed.request_id));
        assert_eq!(
            store.set_mandate(&signed, Some(&keys), false, now()),
            Err(BrokerError::StateChanged)
        );
        // After a reset the marker is gone, but the approval predates the
        // fresh marker store and is refused.
        fs::write(dir.path().join(STATE_FILE), b"corrupt").unwrap();
        let later = now() + time::Duration::seconds(10);
        let mut store = EnvStore::open(dir.path(), uid(), Environment::Simulation, later).unwrap();
        assert_eq!(
            store.set_mandate(
                &signed,
                Some(&keys),
                false,
                now() + time::Duration::seconds(20)
            ),
            Err(BrokerError::ApprovalReplayed)
        );
        // An approval that claims a time just after the reset, within the
        // clock skew, is refused too: it may have been used before it.
        let skewed = sign(
            &key,
            device_id,
            resume_grant(&store),
            later + time::Duration::seconds(20),
        );
        assert_eq!(
            store.resume(&skewed, Some(&keys), later + time::Duration::seconds(25)),
            Err(BrokerError::ApprovalReplayed)
        );
        // A marker older than the TTL is pruned on the next use.
        let mut state = store.state().clone();
        state.replay.used.insert(Uuid::now_v7(), 1);
        store.commit(state).unwrap();
        let after = later + time::Duration::seconds(31);
        let fresh = sign(&key, device_id, resume_grant(&store), after);
        store.resume(&fresh, Some(&keys), after).unwrap();
        assert_eq!(store.state().replay.used.len(), 1);
    }

    #[test]
    fn markers_are_single_use_and_bounded() {
        let (key, device_id, _) = device();
        let mut state = State::fresh(now_ms(opened()));
        let resume = ResumeGrant {
            environment: Environment::Simulation,
            expected_state_sha256: NO_STATE.into(),
        };
        let signed = sign(&key, device_id, resume, now());
        consume(&mut state, &signed, now()).unwrap();
        assert_eq!(
            consume(&mut state, &signed, now()),
            Err(BrokerError::ApprovalReplayed)
        );
        let mut full = State::fresh(now_ms(opened()));
        for _ in 0..MAX_MARKERS {
            full.replay.used.insert(Uuid::now_v7(), now_ms(now()));
        }
        assert_eq!(
            consume(&mut full, &signed, now()),
            Err(BrokerError::StateUnavailable)
        );
    }

    #[test]
    fn set_mandate_checks_environment_expiry_and_limits() {
        let dir = dir();
        let (key, device_id, keys) = device();
        let mut store = open(dir.path());
        let expires = now_ms(now()) + DAY_MS;
        let set = |store: &mut EnvStore, grant: MandateGrant, live: bool| {
            store.set_mandate(
                &sign(&key, device_id, grant, now()),
                Some(&keys),
                live,
                now(),
            )
        };

        // A production mandate needs live on the host, and only the
        // production store takes it.
        let mut live_store = open_env(dir.path(), Environment::Production);
        let live = mandate_grant("alpha", Environment::Production, expires, NO_STATE);
        assert_eq!(
            set(&mut live_store, live.clone(), false),
            Err(BrokerError::EnvironmentNotEnabled)
        );
        assert_eq!(
            set(&mut store, live.clone(), true),
            Err(BrokerError::InvalidMandate)
        );
        let status = set(&mut live_store, live, true).unwrap();
        assert_eq!(status.environment, Environment::Production);
        assert!(status.enabled);

        for bad in [now_ms(now()), now_ms(now()) + MAX_MANDATE_LIFETIME_MS + 1] {
            let grant = mandate_grant("beta", Environment::Simulation, bad, NO_STATE);
            assert_eq!(
                set(&mut store, grant, false),
                Err(BrokerError::InvalidMandate)
            );
        }
        let mut invalid = mandate_grant("beta", Environment::Simulation, expires, NO_STATE);
        invalid.mandate.max_leverage = 0;
        assert_eq!(
            set(&mut store, invalid, false),
            Err(BrokerError::InvalidMandate)
        );

        // The same strategy runs in simulation too, with its own mandate.
        let sim = mandate_grant("alpha", Environment::Simulation, expires, NO_STATE);
        set(&mut store, sim, false).unwrap();
        // Replacing needs the current record's hash.
        let stale = mandate_grant("alpha", Environment::Simulation, expires, NO_STATE);
        assert_eq!(
            set(&mut store, stale, false),
            Err(BrokerError::StateChanged)
        );
        let current = store.strategies()[0].mandate_sha256.clone();
        let replace = mandate_grant("alpha", Environment::Simulation, expires, &current);
        assert_eq!(
            set(&mut store, replace, false).unwrap().environment,
            Environment::Simulation
        );

        for n in 1..MAX_STRATEGIES {
            let grant = mandate_grant(&format!("s{n}"), Environment::Simulation, expires, NO_STATE);
            set(&mut store, grant, false).unwrap();
        }
        let full = mandate_grant("one-more", Environment::Simulation, expires, NO_STATE);
        assert_eq!(
            set(&mut store, full, false),
            Err(BrokerError::TooManyStrategies)
        );
    }

    #[test]
    fn disable_and_tighten_need_a_known_strategy() {
        let dir = dir();
        let (key, device_id, keys) = device();
        let mut store = open(dir.path());
        let expires = now_ms(now()) + DAY_MS;
        let grant = mandate_grant("alpha", Environment::Simulation, expires, NO_STATE);
        let mandate = grant.mandate.clone();
        assert_eq!(
            store.disable(&id("alpha"), now()),
            Err(BrokerError::UnknownStrategy)
        );
        assert_eq!(
            store.tighten(&id("alpha"), &mandate, now()),
            Err(BrokerError::UnknownStrategy)
        );
        store
            .set_mandate(
                &sign(&key, device_id, grant, now()),
                Some(&keys),
                false,
                now(),
            )
            .unwrap();

        let mut tighter = mandate.clone();
        tighter.max_leverage = 2;
        assert!(
            store
                .tighten(&id("alpha"), &tighter, now())
                .unwrap()
                .enabled
        );
        assert_eq!(
            store.state().strategies[&id("alpha")].mandate.max_leverage,
            2
        );
        assert_eq!(
            store.tighten(&id("alpha"), &mandate, now()),
            Err(BrokerError::NotTighter)
        );
        assert!(!store.disable(&id("alpha"), now()).unwrap().enabled);
        // Tightening a disabled strategy keeps it disabled.
        assert!(
            !store
                .tighten(&id("alpha"), &tighter, now())
                .unwrap()
                .enabled
        );
        assert!(!open(dir.path()).strategies()[0].enabled);
    }

    #[test]
    fn tighten_comparator_per_field() {
        let base = Mandate::with_defaults(
            Environment::Simulation,
            2_000,
            vec!["BTCUSDT".into(), "ETHUSDT".into()],
        );
        assert_eq!(check_tighter(&base, &base), Ok(()));
        let d = |v: i64, scale: u32| Decimal::new(v, scale);
        type Change = fn(&mut Mandate);
        // (field, stricter change, looser change)
        let cases: [(&str, Change, Change); 20] = [
            (
                "environment",
                |_| {},
                |m| m.environment = Environment::Production,
            ),
            (
                "expires_at_ms",
                |m| m.expires_at_ms = 1_000,
                |m| m.expires_at_ms = 3_000,
            ),
            (
                "instruments",
                |m| m.instruments = vec!["ETHUSDT".into()],
                |m| m.instruments.push("SOLUSDT".into()),
            ),
            (
                "risk_per_trade_pct",
                |m| m.risk_per_trade_pct = Decimal::new(5, 1),
                |m| m.risk_per_trade_pct = Decimal::TWO,
            ),
            (
                "daily_loss_pct",
                |m| m.daily_loss_pct = Decimal::TWO,
                |m| m.daily_loss_pct = Decimal::from(4),
            ),
            (
                "weekly_loss_pct",
                |m| m.weekly_loss_pct = Decimal::from(5),
                |m| m.weekly_loss_pct = Decimal::from(11),
            ),
            (
                "max_open_positions",
                |m| m.max_open_positions = 1,
                |m| m.max_open_positions = 4,
            ),
            (
                "max_trades_per_day",
                |m| m.max_trades_per_day = 5,
                |m| m.max_trades_per_day = 11,
            ),
            (
                "max_leverage",
                |m| m.max_leverage = 3,
                |m| m.max_leverage = 6,
            ),
            (
                "sl_min_distance_pct",
                |m| m.sl_min_distance_pct = Decimal::new(5, 1),
                |m| m.sl_min_distance_pct = Decimal::new(1, 1),
            ),
            (
                "sl_max_distance_pct",
                |m| m.sl_max_distance_pct = Decimal::from(5),
                |m| m.sl_max_distance_pct = Decimal::from(11),
            ),
            (
                "tp_max_distance_pct",
                |m| m.tp_max_distance_pct = Decimal::from(20),
                |m| m.tp_max_distance_pct = Decimal::from(60),
            ),
            (
                "max_signal_age_ms",
                |m| m.max_signal_age_ms = 30_000,
                |m| m.max_signal_age_ms = 61_000,
            ),
            (
                "max_entry_deviation_bps",
                |m| m.max_entry_deviation_bps = 10,
                |m| m.max_entry_deviation_bps = 51,
            ),
            (
                "slippage_bps",
                |m| m.slippage_bps = 10,
                |m| m.slippage_bps = 40,
            ),
            (
                "stop_slippage_bps",
                |m| m.stop_slippage_bps = 200,
                |m| m.stop_slippage_bps = 50,
            ),
            (
                "maintenance_margin_pct",
                |m| m.maintenance_margin_pct = Decimal::from(5),
                |m| m.maintenance_margin_pct = Decimal::TWO,
            ),
            (
                "cooldown_after_losses",
                |m| m.cooldown_after_losses = 2,
                |m| m.cooldown_after_losses = 4,
            ),
            (
                "cooldown_ms",
                |m| m.cooldown_ms = 8 * 3_600_000,
                |m| m.cooldown_ms = 3_600_000,
            ),
            (
                "strategy",
                |_| {},
                |m| m.strategy.tp1_moves_sl_to_entry = false,
            ),
        ];
        for (field, stricter, looser) in cases {
            let mut m = base.clone();
            stricter(&mut m);
            assert_eq!(check_tighter(&base, &m), Ok(()), "{field} stricter");
            let mut m = base.clone();
            looser(&mut m);
            assert_eq!(check_tighter(&base, &m), Err(field), "{field} looser");
        }
        // Equal decimals of another scale count as equal.
        let mut m = base.clone();
        m.risk_per_trade_pct = d(100, 2);
        assert_eq!(check_tighter(&base, &m), Ok(()));
    }
}
