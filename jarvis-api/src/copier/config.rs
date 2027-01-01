//! A channel's config document, the owner's signed approval of one version,
//! and [`ApprovedConfig`]: the only way to a config that may take entries.

use std::collections::{BTreeMap, BTreeSet};

use jarvis_client_core::copier::{ConfigOperation, CopierConfigApproval};
use jarvis_identity::{self as identity, IdentityError};
use jarvis_signal_template::{CompiledTemplate, Template};
use jarvis_store::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::store::{self, CopierStoreError};
use super::CLOCK_DIFFERENCE;

/// A device's clock may be this far ahead.
const CLOCK_SKEW: Duration = Duration::seconds(30);
/// The app shows at most this many changed fields of a version.
const MAX_DIFF: usize = 64;
/// JSON length of one shown value.
const MAX_DIFF_VALUE: usize = 4000;

/// One approved unit: how to read the channel's messages, and which contract
/// each instrument is in each environment. An instrument without a contract
/// is not traded there.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    template: Template,
    symbols: Symbols,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Symbols {
    pub simulation: BTreeMap<String, String>,
    pub production: BTreeMap<String, String>,
}

/// A config document that passed every check.
pub struct Config {
    document: Document,
    template: CompiledTemplate,
}

impl Config {
    /// The error is about the owner's own document and is shown to them.
    pub fn parse(json: &str) -> Result<Self, String> {
        if json.len() > store::MAX_CONFIG_BYTES {
            return Err("the config is larger than 80 KiB".into());
        }
        let document: Document =
            serde_json::from_str(json).map_err(|e| format!("invalid config: {e}"))?;
        let template =
            serde_json::to_string(&document.template).map_err(|_| "invalid config".to_string())?;
        let template = Template::compile(&template).map_err(|e| format!("template: {e}"))?;
        for (instrument, symbol) in document
            .symbols
            .simulation
            .iter()
            .chain(&document.symbols.production)
        {
            if !document.template.instruments.contains_key(instrument) {
                return Err(format!("symbols: {instrument} is not in the template"));
            }
            if !(2..=32).contains(&symbol.len())
                || !symbol
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err("symbols: a contract is 2 to 32 capitals and digits".into());
            }
        }
        Ok(Self { document, template })
    }

    /// The bytes to store and sign: compact, in a fixed field order.
    pub fn canonical(&self) -> Result<String, String> {
        serde_json::to_string(&self.document).map_err(|_| "invalid config".into())
    }

    pub fn template(&self) -> &CompiledTemplate {
        &self.template
    }

    pub fn symbols(&self) -> &Symbols {
        &self.document.symbols
    }
}

/// The fields that differ between two config documents, as
/// `{field, from, to}` with a dotted path. A field that is not there is null.
/// What does not fit is counted or marked, never left out silently: the owner
/// approves on this.
pub fn diff(from: &Value, to: &Value) -> Vec<Value> {
    let mut rows = Vec::new();
    compare("", from, to, &mut rows);
    if rows.len() > MAX_DIFF {
        let more = rows.len() - (MAX_DIFF - 1);
        rows.truncate(MAX_DIFF - 1);
        rows.push(json!({
            "field": "more", "from": null, "to": format!("{more} more fields changed"),
        }));
    }
    rows
}

fn compare(path: &str, from: &Value, to: &Value, rows: &mut Vec<Value>) {
    let at = |key: &str| match path {
        "" => key.to_owned(),
        path => format!("{path}.{key}"),
    };
    match (from, to) {
        _ if from == to => {}
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                let field = |map: &Map<String, Value>| map.get(key).cloned().unwrap_or_default();
                compare(&at(key), &field(a), &field(b), rows);
            }
        }
        // A pattern may be long, so each is a row of its own.
        (Value::Array(a), Value::Array(b))
            if matches!(path, "template.entry_patterns" | "template.followups") =>
        {
            for index in 0..a.len().max(b.len()) {
                let item = |list: &[Value]| list.get(index).cloned().unwrap_or_default();
                compare(&at(&index.to_string()), &item(a), &item(b), rows);
            }
        }
        _ => rows.push(json!({"field": path, "from": shown(from), "to": shown(to)})),
    }
}

fn shown(value: &Value) -> Value {
    let text = value.to_string();
    if text.chars().count() <= MAX_DIFF_VALUE {
        return value.clone();
    }
    let start: String = text.chars().take(MAX_DIFF_VALUE / 4).collect();
    format!("{start} … (cut, see the config)").into()
}

/// The owner's signed request to activate one version, as sent and stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedApproval {
    request_id: Uuid,
    nonce_hex: String,
    user_id: Uuid,
    device_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    issued_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
    operation: ConfigOperation,
    signature_hex: String,
}

#[derive(Debug)]
pub enum ApprovalError {
    /// Not a well-formed approval of this version by this session's device.
    Invalid,
    Expired,
    /// The signature does not fit, or the device may not approve (any more).
    Denied,
    /// The signature is good, and its device was revoked since. No entry may
    /// leave on it. See [`ExitConfig`] for what still may.
    Revoked,
    /// The stored version no longer passes the checks.
    Config,
    /// The device key could not be read.
    Unavailable,
    Store(CopierStoreError),
}

impl ApprovalError {
    /// The database did not answer, so this says nothing about the approval:
    /// wait and try again. Any other error is a refusal.
    pub fn is_unavailable(&self) -> bool {
        match self {
            Self::Unavailable => true,
            Self::Store(error) => error.is_unavailable(),
            _ => false,
        }
    }
}

impl From<CopierStoreError> for ApprovalError {
    fn from(error: CopierStoreError) -> Self {
        Self::Store(error)
    }
}

impl SignedApproval {
    pub fn version(&self) -> u32 {
        self.operation.version
    }

    fn message(&self) -> Result<Vec<u8>, ApprovalError> {
        // The signature covers whole seconds only.
        if self.issued_at.nanosecond() != 0 || self.expires_at.nanosecond() != 0 {
            return Err(ApprovalError::Invalid);
        }
        CopierConfigApproval {
            request_id: self.request_id,
            nonce_hex: self.nonce_hex.clone(),
            user_id: self.user_id,
            device_id: self.device_id,
            issued_at: self.issued_at.unix_timestamp(),
            expires_at: self.expires_at.unix_timestamp(),
            operation: self.operation.clone(),
        }
        .message()
        .map_err(|_| ApprovalError::Invalid)
    }

    fn check_time(&self, now: OffsetDateTime) -> Result<(), ApprovalError> {
        if now >= self.expires_at || now < self.issued_at - CLOCK_SKEW {
            return Err(ApprovalError::Expired);
        }
        Ok(())
    }
}

/// The config of a stored version, when `signed` is the owner's approval of
/// its exact bytes by a device that may still approve.
async fn verify(
    db: &Database,
    stored: &store::Config,
    signed: &SignedApproval,
) -> Result<Config, ApprovalError> {
    match check(db, stored, signed).await? {
        (config, None) => Ok(config),
        (_, Some(_)) => Err(ApprovalError::Revoked),
    }
}

/// The same, also of a device that was revoked since, with the time of that.
/// It hashes the document itself and trusts no hash or flag from the database.
async fn check(
    db: &Database,
    stored: &store::Config,
    signed: &SignedApproval,
) -> Result<(Config, Option<OffsetDateTime>), ApprovalError> {
    let operation = &signed.operation;
    let hash = hex::encode(Sha256::digest(stored.config.as_bytes()));
    if operation.channel_id != stored.channel_id
        || operation.version != stored.version
        || operation.config_sha256 != hash
    {
        return Err(ApprovalError::Invalid);
    }
    let message = signed.message()?;
    let signature = hex::decode(&signed.signature_hex).map_err(|_| ApprovalError::Invalid)?;
    let (user, device) = (signed.user_id, signed.device_id);
    let unavailable =
        |error: &_| matches!(error, IdentityError::DatabaseSurreal | IdentityError::Busy);
    let revoked_at =
        match identity::verify_device_signature(db, user, device, &message, &signature).await {
            Ok(()) => None,
            Err(error) if unavailable(&error) => return Err(ApprovalError::Unavailable),
            Err(_) => {
                let revoked = identity::revoked_signer(db, user, device, &message, &signature);
                let revoked = revoked.await.map_err(|_| ApprovalError::Unavailable)?;
                Some(revoked.ok_or(ApprovalError::Denied)?)
            }
        };
    let config = Config::parse(&stored.config).map_err(|_| ApprovalError::Config)?;
    Ok((config, revoked_at))
}

fn parse_signed(stored: &store::StoredApproval) -> Result<SignedApproval, ApprovalError> {
    serde_json::from_str(&stored.signed).map_err(|_| ApprovalError::Invalid)
}

/// A config version whose exact bytes the owner signed, checked against the
/// device's current key when this was loaded. Nothing else may take entries.
/// That key comes from the database, not from a pinned file: whoever can
/// replace a device key there can approve. The broker's signed mandate, checked
/// against pinned keys, limits what that is worth.
pub struct ApprovedConfig {
    version: u32,
    config: Config,
    /// The later of the signed time and the time it was stored.
    approved_at: OffsetDateTime,
}

impl ApprovedConfig {
    /// The only constructor: the channel's active config, verified again.
    /// `None` when the channel is not active. Only the approval that activated
    /// it counts: an older one of the same version may be from before a stop.
    /// With an error the channel takes no entries; see
    /// [`ApprovalError::is_unavailable`].
    pub async fn load(db: &Database, channel_id: &str) -> Result<Option<Self>, ApprovalError> {
        let Some(active) = store::active_config(db, channel_id).await? else {
            return Ok(None);
        };
        let signed = parse_signed(&active.approval)?;
        Ok(Some(Self {
            version: active.config.version,
            config: verify(db, &active.config, &signed).await?,
            approved_at: signed.issued_at.max(active.approval.approved_at),
        }))
    }

    /// For tests of what follows from one.
    #[cfg(test)]
    pub(super) fn fixture(version: u32, document: &Value, approved_at: OffsetDateTime) -> Self {
        Self {
            version,
            config: Config::parse(&document.to_string()).unwrap(),
            approved_at,
        }
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Whether a message was surely posted after the approval. An earlier one
    /// is never an entry, however it is edited.
    pub fn covers(&self, posted_at: OffsetDateTime) -> bool {
        posted_at > self.approved_at + CLOCK_DIFFERENCE
    }
}

/// The version a trade was opened with, active or not, verified again. It
/// only reads follow-ups for that trade: it has no contracts, and an entry
/// needs an [`ApprovedConfig`].
pub struct ExitConfig {
    version: u32,
    config: Config,
}

impl ExitConfig {
    /// Any approval of the version that still verifies will do. So does one of
    /// a device that was revoked later: the owner chose that follow-ups of open
    /// trades go on then. It has to be from before that, by the time Core
    /// stored it too, because the signer chooses the time in the approval.
    pub async fn load(
        db: &Database,
        channel_id: &str,
        version: u32,
    ) -> Result<Self, ApprovalError> {
        let stored = store::config(db, channel_id, version)
            .await?
            .ok_or(CopierStoreError::NotFound)?;
        let mut refused = ApprovalError::Invalid;
        for approval in store::approvals(db, &stored, store::MAX_LIST).await? {
            let verified = match parse_signed(&approval) {
                Ok(signed) => match check(db, &stored, &signed).await {
                    Ok((_, Some(revoked_at)))
                        if signed.issued_at.max(approval.approved_at) >= revoked_at =>
                    {
                        Err(ApprovalError::Denied)
                    }
                    checked => checked.map(|(config, _)| config),
                },
                Err(error) => Err(error),
            };
            match verified {
                Ok(config) => return Ok(Self { version, config }),
                Err(error @ (ApprovalError::Invalid | ApprovalError::Denied)) => refused = error,
                Err(error) => return Err(error),
            }
        }
        Err(refused)
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn template(&self) -> &CompiledTemplate {
        self.config.template()
    }
}

/// Activate the version the owner signed for with this session's own device.
/// The store refuses it when the active config is no longer the one the owner
/// saw, and refuses a request id it has seen.
pub async fn approve(
    db: &Database,
    user_id: Uuid,
    device_id: Uuid,
    channel_id: &str,
    signed: &SignedApproval,
    now: OffsetDateTime,
) -> Result<(), ApprovalError> {
    let operation = &signed.operation;
    if (signed.user_id, signed.device_id) != (user_id, device_id)
        || operation.channel_id != channel_id
    {
        return Err(ApprovalError::Invalid);
    }
    signed.check_time(now)?;
    let stored = store::config(db, channel_id, operation.version)
        .await?
        .ok_or(CopierStoreError::NotFound)?;
    verify(db, &stored, signed).await?;
    store::approve(
        db,
        &store::Approval {
            request_id: signed.request_id,
            channel_id: channel_id.to_owned(),
            version: operation.version,
            config_sha256: operation.config_sha256.clone(),
            expected_state_sha256: operation.expected_state_sha256.clone(),
            signed: serde_json::to_string(signed).map_err(|_| ApprovalError::Invalid)?,
            changed_by: device_id.to_string(),
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::copier) fn document() -> Value {
        json!({
            "template": {
                "version": 1,
                "authors": ["31"],
                "instruments": {"XAUUSD": ["gold"]},
                "entry_patterns": [
                    "(?P<side>buy|sell) (?P<instrument>gold) sl (?P<sl>[0-9.]+) tp (?P<tp1>[0-9.]+)"
                ],
                "side_words": {"buy": ["buy"], "sell": ["sell"]},
                "followups": [{"actions": ["move_sl_to_entry"], "pattern": "sl to entry"}],
                "decimal_separator": "."
            },
            "symbols": {"simulation": {"XAUUSD": "XAUTUSDT"}, "production": {}}
        })
    }

    #[test]
    fn a_config_is_checked_and_has_one_spelling() {
        let config = Config::parse(&document().to_string()).unwrap();
        let canonical = config.canonical().unwrap();
        let pretty = serde_json::to_string_pretty(&document()).unwrap();
        let same = Config::parse(&pretty).unwrap().canonical().unwrap();
        assert_eq!(canonical, same);
        assert_eq!(
            Config::parse(&canonical).unwrap().canonical(),
            Ok(canonical)
        );
        assert_eq!(config.symbols().simulation["XAUUSD"], "XAUTUSDT");

        for (pointer, value) in [
            ("/template/version", json!(2)),
            ("/template/entry_patterns/0", json!("(")),
            ("/symbols/simulation/XAUUSD", json!("xautusdt")),
            ("/symbols/simulation/XAUUSD", json!("../XAUT")),
            ("/symbols/production", json!({"BTCUSD": "BTCUSDT"})),
            ("/symbols", json!({"simulation": {}})),
            (
                "/symbols",
                json!({"simulation": {}, "production": {}, "live": {}}),
            ),
        ] {
            let mut bad = document();
            *bad.pointer_mut(pointer).unwrap() = value;
            assert!(Config::parse(&bad.to_string()).is_err(), "{pointer}");
        }
        assert!(Config::parse(&" ".repeat(store::MAX_CONFIG_BYTES + 1)).is_err());
    }

    #[test]
    fn the_diff_names_every_change_or_says_how_many_are_left() {
        let from = document();
        assert!(diff(&from, &from).is_empty());
        let mut to = document();
        to["template"]["authors"] = json!(["31", "32"]);
        to["template"]["entry_patterns"][0] = json!("x".repeat(5000));
        to["template"]["followups"][0]["pattern"] = json!("stop to entry");
        to["symbols"]["production"]["XAUUSD"] = json!("XAUUSDT");
        let rows = diff(&from, &to);
        let fields: Vec<_> = rows.iter().map(|r| r["field"].as_str().unwrap()).collect();
        assert_eq!(
            fields,
            [
                "symbols.production.XAUUSD",
                "template.authors",
                "template.entry_patterns.0",
                "template.followups.0.pattern",
            ]
        );
        assert_eq!(rows[0]["from"], Value::Null);
        assert_eq!(rows[1]["to"], json!(["31", "32"]));
        assert!(rows[2]["to"].as_str().unwrap().contains("cut"));

        for index in 0..100 {
            to["symbols"]["simulation"][format!("I{index}")] = json!("X");
        }
        let rows = diff(&from, &to);
        assert_eq!(rows.len(), MAX_DIFF);
        assert_eq!(rows[MAX_DIFF - 1]["to"], "41 more fields changed");
    }

    #[test]
    fn an_approval_is_only_good_in_its_window_and_in_whole_seconds() {
        let at = |seconds| OffsetDateTime::from_unix_timestamp(seconds).unwrap();
        let signed = SignedApproval {
            request_id: Uuid::from_bytes([1; 16]),
            nonce_hex: "02".repeat(32),
            user_id: Uuid::from_bytes([3; 16]),
            device_id: Uuid::from_bytes([4; 16]),
            issued_at: at(1000),
            expires_at: at(1120),
            operation: ConfigOperation::new("11".into(), 1, b"{}", "00".repeat(32)),
            signature_hex: String::new(),
        };
        assert!(signed.message().is_ok());
        for (now, ok) in [(969, false), (970, true), (1119, true), (1120, false)] {
            assert_eq!(signed.check_time(at(now)).is_ok(), ok, "{now}");
        }
        let fraction = SignedApproval {
            expires_at: at(1120) + Duration::milliseconds(1),
            ..signed.clone()
        };
        assert!(matches!(fraction.message(), Err(ApprovalError::Invalid)));
        let long = SignedApproval {
            expires_at: at(1301),
            ..signed
        };
        assert!(matches!(long.message(), Err(ApprovalError::Invalid)));
    }

    #[test]
    fn a_message_counts_only_when_surely_posted_after_the_approval() {
        let at = |seconds| OffsetDateTime::from_unix_timestamp(seconds).unwrap();
        let approved = ApprovedConfig {
            version: 1,
            config: Config::parse(&document().to_string()).unwrap(),
            approved_at: at(1000),
        };
        assert!(!approved.covers(at(1005)));
        assert!(approved.covers(at(1006)));
    }
}
