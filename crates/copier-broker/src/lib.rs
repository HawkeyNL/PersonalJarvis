//! Local WEEX signal-copier broker: the only process that will hold the WEEX
//! API keys. It keeps the owner-signed copier mandates, the halt switch and
//! the single-use approval markers in its own state directory, and answers a
//! closed set of typed requests over a Unix socket, only for peers whose
//! kernel-reported uid is allowlisted.
//!
//! Framing mirrors the other Jarvis brokers: one JSON request line of at most
//! [`MAX_REQUEST_BYTES`], answered by one JSON reply line of at most
//! [`MAX_REPLY_BYTES`], then the broker closes the connection.
//!
//! This version places no orders: [`BrokerRequest::Open`] and
//! [`BrokerRequest::Followup`] answer `not_implemented`, and a requested
//! flatten is recorded but not executed.
//!
//! Who may change what:
//! - `Halt` needs no signature and is always accepted.
//! - `Resume` and `SetMandate` (enable or loosen) need an approval signed on a
//!   pinned owner device ([`signed`]).
//! - `Tighten` and `Disable` need no signature: they can only reduce risk.
//! - Simulation and production run side by side, each with its own
//!   credentials, mandates, halt switch and ledger ([`state`]). A production
//!   mandate is accepted only when live trading is enabled on the host and
//!   live credentials are present ([`creds`]); simulation never needs live
//!   to be enabled or configured.

use jarvis_copier_risk::{Environment, Mandate};
use serde::{Deserialize, Serialize};

pub mod creds;
pub mod server;
pub mod signed;
pub mod state;

use signed::{MandateGrant, ResumeGrant, SignedRequest};

/// Socket directory created by the unit (setgid to Core's group).
pub const DEFAULT_SOCKET: &str = "/run/jarvis-copier-broker/broker.sock";
/// systemd `StateDirectory=jarvis-copier-broker`.
pub const DEFAULT_STATE_DIR: &str = "/var/lib/jarvis-copier-broker";
/// A signed mandate (at most 16 KiB of JSON) plus its envelope fits.
pub const MAX_REQUEST_BYTES: usize = 32 * 1024;
pub const MAX_REPLY_BYTES: usize = 64 * 1024;
/// Most strategies (one mandate each) the broker keeps.
pub const MAX_STRATEGIES: usize = 32;
const MAX_STRATEGY_ID_BYTES: usize = 64;

/// Owner-chosen strategy name: 1-64 of `a-z`, `0-9`, `_` and `-`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StrategyId(String);

impl StrategyId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for StrategyId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if (1..=MAX_STRATEGY_ID_BYTES).contains(&value.len())
            && value
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
        {
            Ok(Self(value))
        } else {
            Err("invalid strategy id")
        }
    }
}

impl From<StrategyId> for String {
    fn from(id: StrategyId) -> Self {
        id.0
    }
}

/// The complete set of requests the broker serves.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrokerRequest {
    Status {},
    /// Stop all new copier activity in one environment, or in both when
    /// `environment` is absent. `flatten` also asks to close the copier's
    /// own positions; it is recorded, and executing it comes with order
    /// execution.
    Halt {
        flatten: bool,
        #[serde(default)]
        environment: Option<Environment>,
    },
    Resume {
        signed: SignedRequest<ResumeGrant>,
    },
    SetMandate {
        signed: SignedRequest<MandateGrant>,
    },
    Tighten {
        strategy_id: StrategyId,
        mandate: Mandate,
    },
    Disable {
        strategy_id: StrategyId,
        environment: Environment,
    },
    /// Trading requests. Their payload is defined with order execution; this
    /// version answers `not_implemented`.
    Open {
        strategy_id: StrategyId,
    },
    Followup {
        strategy_id: StrategyId,
    },
}

impl BrokerRequest {
    /// Fixed name for audit logs.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Status {} => "status",
            Self::Halt { .. } => "halt",
            Self::Resume { .. } => "resume",
            Self::SetMandate { .. } => "set_mandate",
            Self::Tighten { .. } => "tighten",
            Self::Disable { .. } => "disable",
            Self::Open { .. } => "open",
            Self::Followup { .. } => "followup",
        }
    }

    fn strategy_id(&self) -> Option<&StrategyId> {
        match self {
            Self::SetMandate { signed } => Some(&signed.operation.strategy_id),
            Self::Tighten { strategy_id, .. }
            | Self::Disable { strategy_id, .. }
            | Self::Open { strategy_id }
            | Self::Followup { strategy_id } => Some(strategy_id),
            Self::Status {} | Self::Halt { .. } | Self::Resume { .. } => None,
        }
    }

    fn device_id(&self) -> Option<uuid::Uuid> {
        match self {
            Self::Resume { signed } => Some(signed.device_id),
            Self::SetMandate { signed } => Some(signed.device_id),
            _ => None,
        }
    }
}

/// Reply line: `{"ok": <data>}` or `{"error": {"code": ...}}`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply<T> {
    Ok(T),
    Error(BrokerError),
}

/// Errors on the broker socket: fixed codes, never a key, credential,
/// signature or request content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum BrokerError {
    #[error("invalid copier broker request")]
    InvalidRequest,
    #[error("copier broker is busy")]
    Busy,
    #[error("copier broker request timed out")]
    Timeout,
    #[error("this caller may not send this request")]
    PeerNotAllowed,
    #[error("not implemented yet")]
    NotImplemented,
    #[error("invalid approval")]
    InvalidApproval,
    #[error("approval expired")]
    ApprovalExpired,
    #[error("device not trusted for copier changes")]
    DeviceNotTrusted,
    #[error("invalid owner device signature")]
    InvalidSignature,
    #[error("approval already used")]
    ApprovalReplayed,
    #[error("broker state changed since the approval was signed")]
    StateChanged,
    #[error("environment not enabled on this host")]
    EnvironmentNotEnabled,
    #[error("invalid mandate")]
    InvalidMandate,
    #[error("change would loosen a limit")]
    NotTighter,
    #[error("unknown strategy")]
    UnknownStrategy,
    #[error("too many strategies")]
    TooManyStrategies,
    #[error("broker state unavailable")]
    StateUnavailable,
}

/// Per-environment flags in [`StatusReply`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerEnvironment {
    pub simulation: bool,
    pub production: bool,
}

/// Conditions that limit what the broker can do, as fixed codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Issue {
    /// No usable simulation API key.
    CredentialsMissing,
    /// No readable or no pinned device keys: signed requests are refused.
    TrustedKeysMissing,
    /// An environment's state was missing, unreadable or corrupt at start;
    /// it was set aside and that environment started halted with no
    /// mandates.
    StateReset,
    /// A halt holds in memory only: its write failed, and a restart would
    /// load the last written state, which may be unhalted.
    HaltNotPersisted,
    /// An enabled production mandate exists but no production client: live
    /// was switched off or its credentials are gone. No production order may
    /// be placed until live is back, and Status shows why.
    ProductionMandatesWhileLiveDisabled,
}

/// Answer to [`BrokerRequest::Status`]: states, hashes the owner signs
/// against, and booleans. Never a key, secret, signature or peer uid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReply {
    pub version: String,
    /// `JARVIS_COPIER_LIVE_ENABLED=true` on the host.
    pub live_enabled: bool,
    pub issues: Vec<Issue>,
    pub simulation: EnvironmentStatus,
    pub production: EnvironmentStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentStatus {
    /// An exchange client exists for the environment.
    pub available: bool,
    /// All three API credential files are present.
    pub credentials: bool,
    pub halted: bool,
    pub flatten_pending: bool,
    pub halt_persisted: bool,
    /// This environment's state was reset at start (see [`Issue::StateReset`]).
    pub reset: bool,
    /// The `expected_state_sha256` a `Resume` approval for this environment
    /// must carry.
    pub halt_sha256: String,
    pub strategies: Vec<StrategyStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyStatus {
    pub id: StrategyId,
    pub enabled: bool,
    pub environment: Environment,
    pub expires_at_ms: u64,
    /// The `expected_state_sha256` a `SetMandate` approval for this strategy
    /// must carry.
    pub mandate_sha256: String,
}

/// Answer to `Halt` and `Resume`: both environments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltReply {
    pub simulation: HaltState,
    pub production: HaltState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltState {
    pub halted: bool,
    pub flatten_pending: bool,
    /// False when the halt holds in memory only: the state write failed, and
    /// a restart would load the last written state, which may be unhalted.
    pub persisted: bool,
}

/// Last three characters, for audit lines only.
fn mask(id: &str) -> String {
    let start = id.len().saturating_sub(3);
    match id.get(start..) {
        Some(tail) if id.len() > 3 => format!("***{tail}"),
        _ => "***".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Result<BrokerRequest, serde_json::Error> {
        serde_json::from_str(json)
    }

    #[test]
    fn parses_the_closed_request_set() {
        assert!(matches!(
            parse(r#"{"kind":"status"}"#),
            Ok(BrokerRequest::Status {})
        ));
        assert!(matches!(
            parse(r#"{"kind":"halt","flatten":true}"#),
            Ok(BrokerRequest::Halt {
                flatten: true,
                environment: None
            })
        ));
        assert!(matches!(
            parse(r#"{"kind":"halt","flatten":false,"environment":"production"}"#),
            Ok(BrokerRequest::Halt {
                flatten: false,
                environment: Some(Environment::Production)
            })
        ));
        assert!(matches!(
            parse(r#"{"kind":"disable","strategy_id":"alpha-1","environment":"simulation"}"#),
            Ok(BrokerRequest::Disable { .. })
        ));
        assert!(matches!(
            parse(r#"{"kind":"open","strategy_id":"alpha"}"#),
            Ok(BrokerRequest::Open { .. })
        ));
    }

    #[test]
    fn refuses_unknown_kinds_fields_and_missing_fields() {
        for json in [
            r#"{"kind":"place_order"}"#,
            r#"{"kind":"withdraw","amount":"1"}"#,
            r#"{"kind":"status","extra":1}"#,
            r#"{"kind":"halt"}"#,
            r#"{"kind":"halt","flatten":"yes"}"#,
            r#"{"kind":"disable","strategy_id":"a","environment":"simulation","force":true}"#,
            r#"{"kind":"disable","strategy_id":"a"}"#,
            r#"{"kind":"halt","flatten":false,"environment":"live"}"#,
            r#"{"kind":"tighten","strategy_id":"a"}"#,
            r#"{"kind":"resume","signed":{}}"#,
            r#"{"flatten":false}"#,
            r#"[]"#,
        ] {
            assert!(parse(json).is_err(), "{json}");
        }
    }

    #[test]
    fn strategy_ids_are_bounded_and_plain() {
        let ok = "a".repeat(MAX_STRATEGY_ID_BYTES);
        assert!(StrategyId::try_from(ok).is_ok());
        for bad in [
            String::new(),
            "a".repeat(MAX_STRATEGY_ID_BYTES + 1),
            "Alpha".into(),
            "a b".into(),
            "a/../b".into(),
            "a\n".into(),
            "ä".into(),
        ] {
            assert!(StrategyId::try_from(bad.clone()).is_err(), "{bad:?}");
            let json = serde_json::json!({"kind": "disable", "strategy_id": bad, "environment": "simulation"})
                .to_string();
            assert!(parse(&json).is_err(), "{json}");
        }
    }

    #[test]
    fn masks_ids_for_audit_lines() {
        assert_eq!(mask("alpha-strategy"), "***egy");
        assert_eq!(mask("abc"), "***");
        assert_eq!(mask(""), "***");
    }
}
