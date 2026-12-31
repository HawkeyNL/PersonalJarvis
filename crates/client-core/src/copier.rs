//! Shared signing bytes for the signal-copier approvals: set a mandate, lift
//! a halt, approve a channel config. Like [`crate::model_control`], this
//! module neither authenticates the owner nor executes an operation, and it
//! does not judge limits: the copier broker validates the mandate itself.
//!
//! The mandate types mirror `jarvis_copier_risk::Mandate`, because the broker
//! depends on this crate. A parity test in `jarvis-copier-broker` fails when
//! the two differ.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use uuid::Uuid;

use crate::{is_hex_of_len, model_control::approval_message, ED25519_SIGNATURE_HEX_LEN};

/// What one approval signs. The canonical payload is the compact serde_json
/// of the operation, so field order is part of the format.
pub trait CopierOperation: Serialize {
    const ACTION: &'static str;
    /// SHA-256 (hex) of the state the owner saw.
    fn expected_state_sha256(&self) -> &str;
    fn validate(&self) -> Result<(), &'static str> {
        Ok(())
    }
}

/// Public, non-secret approval data. Native clients must verify local device
/// and origin binding, obtain fresh OS authentication, then sign `message()`.
/// Times are Unix seconds: the signature covers whole seconds only, and the
/// broker refuses a fraction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopierApproval<O> {
    pub request_id: Uuid,
    pub nonce_hex: String,
    pub user_id: Uuid,
    pub device_id: Uuid,
    pub issued_at: i64,
    pub expires_at: i64,
    pub operation: O,
}

/// `copier.set_mandate`, verified by the copier broker.
pub type CopierMandateApproval = CopierApproval<MandateOperation>;
/// `copier.resume`, verified by the copier broker.
pub type CopierResumeApproval = CopierApproval<ResumeOperation>;
/// `copier.approve_config`, verified by Core.
pub type CopierConfigApproval = CopierApproval<ConfigOperation>;

impl<O: CopierOperation> CopierApproval<O> {
    pub fn canonical_payload(&self) -> Result<Vec<u8>, &'static str> {
        serde_json::to_vec(&self.operation).map_err(|_| "invalid operation")
    }

    pub fn message(&self) -> Result<Vec<u8>, &'static str> {
        self.operation.validate()?;
        let state =
            lower_hex32(self.operation.expected_state_sha256()).ok_or("invalid state hash")?;
        let nonce = lower_hex32(&self.nonce_hex).ok_or("invalid nonce")?;
        approval_message(
            O::ACTION,
            &Sha256::digest(self.canonical_payload()?).into(),
            self.request_id,
            &nonce,
            self.user_id,
            self.device_id,
            seconds(self.issued_at)?,
            seconds(self.expires_at)?,
            &state,
        )
    }

    /// Produce only the narrow signed request, never arbitrary signed JSON.
    pub fn signed_request(&self, signature_hex: &str) -> Result<serde_json::Value, &'static str> {
        self.message()?;
        if !is_lower_hex(signature_hex, ED25519_SIGNATURE_HEX_LEN) {
            return Err("invalid signature");
        }
        let rfc3339 = |at| seconds(at)?.format(&Rfc3339).map_err(|_| "invalid time");
        Ok(serde_json::json!({
            "request_id": self.request_id, "nonce_hex": self.nonce_hex,
            "user_id": self.user_id, "device_id": self.device_id,
            "issued_at": rfc3339(self.issued_at)?,
            "expires_at": rfc3339(self.expires_at)?,
            "operation": self.operation, "signature_hex": signature_hex,
        }))
    }
}

/// Lowercase only: hashes are also compared as text, and one spelling keeps
/// the signed bytes the same on every client.
fn is_lower_hex(value: &str, len: usize) -> bool {
    is_hex_of_len(value, len) && !value.bytes().any(|b| b.is_ascii_uppercase())
}

fn lower_hex32(value: &str) -> Option<[u8; 32]> {
    if !is_lower_hex(value, 64) {
        return None;
    }
    hex::decode(value).ok()?.try_into().ok()
}

fn seconds(at: i64) -> Result<OffsetDateTime, &'static str> {
    OffsetDateTime::from_unix_timestamp(at).map_err(|_| "invalid time")
}

/// Enable a strategy or replace its mandate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MandateOperation {
    pub strategy_id: String,
    pub mandate: CopierMandate,
    /// The strategy's `mandate_sha256` from the broker status, or SHA-256 of
    /// nothing for a new strategy.
    pub expected_state_sha256: String,
}

impl CopierOperation for MandateOperation {
    const ACTION: &'static str = "copier.set_mandate";

    fn expected_state_sha256(&self) -> &str {
        &self.expected_state_sha256
    }

    fn validate(&self) -> Result<(), &'static str> {
        // The broker's `StrategyId` and WEEX symbol rules. It refuses anything
        // else, so the owner should not be asked to sign it.
        if !(1..=64).contains(&self.strategy_id.len())
            || !self
                .strategy_id
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
        {
            return Err("invalid strategy id");
        }
        let m = &self.mandate;
        if !m.instruments.iter().all(|symbol| {
            (1..=32).contains(&symbol.len())
                && symbol
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        }) {
            return Err("invalid mandate instrument");
        }
        let decimals = [
            &m.risk_per_trade_pct,
            &m.daily_loss_pct,
            &m.weekly_loss_pct,
            &m.sl_min_distance_pct,
            &m.sl_max_distance_pct,
            &m.tp_max_distance_pct,
            &m.maintenance_margin_pct,
        ];
        if decimals
            .into_iter()
            .chain(&m.strategy.tp_allocation_pct)
            .all(|value| is_plain_decimal(value))
        {
            Ok(())
        } else {
            Err("invalid mandate decimal")
        }
    }
}

/// Lift the halt of one environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeOperation {
    pub environment: CopierEnvironment,
    /// That environment's `halt_sha256` from the broker status.
    pub expected_state_sha256: String,
}

impl CopierOperation for ResumeOperation {
    const ACTION: &'static str = "copier.resume";

    fn expected_state_sha256(&self) -> &str {
        &self.expected_state_sha256
    }
}

/// Activate one immutable version of a channel's config.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigOperation {
    /// Discord snowflake, as a string: it does not fit a JavaScript number.
    pub channel_id: String,
    pub version: u32,
    pub config_sha256: String,
    /// `config_sha256` of the active version, or SHA-256 of nothing when the
    /// channel has none.
    pub expected_state_sha256: String,
}

impl ConfigOperation {
    /// Hashes `config` itself: pass the exact bytes the owner reviewed, so a
    /// hash from elsewhere is never signed for them.
    pub fn new(
        channel_id: String,
        version: u32,
        config: &[u8],
        expected_state_sha256: String,
    ) -> Self {
        Self {
            channel_id,
            version,
            config_sha256: hex::encode(Sha256::digest(config)),
            expected_state_sha256,
        }
    }
}

impl CopierOperation for ConfigOperation {
    const ACTION: &'static str = "copier.approve_config";

    fn expected_state_sha256(&self) -> &str {
        &self.expected_state_sha256
    }

    fn validate(&self) -> Result<(), &'static str> {
        if !(1..=20).contains(&self.channel_id.len())
            || !self.channel_id.bytes().all(|b| b.is_ascii_digit())
            || self.version == 0
            || !is_lower_hex(&self.config_sha256, 64)
        {
            return Err("invalid config operation");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopierEnvironment {
    Simulation,
    Production,
}

/// The owner-signed limits of one strategy, in the broker's field order. See
/// `jarvis_copier_risk::Mandate` for the meaning and range of each field.
/// Percentages are plain decimal strings such as `"0.25"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopierMandate {
    pub environment: CopierEnvironment,
    pub expires_at_ms: u64,
    pub instruments: Vec<String>,
    pub risk_per_trade_pct: String,
    pub daily_loss_pct: String,
    pub weekly_loss_pct: String,
    pub max_open_positions: u32,
    pub max_trades_per_day: u32,
    pub max_leverage: u32,
    pub sl_min_distance_pct: String,
    pub sl_max_distance_pct: String,
    pub tp_max_distance_pct: String,
    pub max_signal_age_ms: u64,
    pub max_entry_deviation_bps: u32,
    pub slippage_bps: u32,
    pub stop_slippage_bps: u32,
    pub maintenance_margin_pct: String,
    pub cooldown_after_losses: u32,
    pub cooldown_ms: u64,
    pub strategy: CopierStrategy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopierStrategy {
    pub entry_mode: CopierEntryMode,
    pub tp1_moves_sl_to_entry: bool,
    pub tp_allocation_pct: Vec<String>,
    pub trim_some: CopierTrimSome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopierEntryMode {
    Split,
    BestPrice,
    MarketIfInside,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopierTrimSome {
    MoveSlToEntry,
    Ignore,
}

/// `0.25`, not `.25`, `+0.25`, `00.25`, `2.5e-1` or `0,25`. The broker parses
/// and re-serializes the number before it checks the signature; only the
/// plain form keeps its exact bytes.
fn is_plain_decimal(value: &str) -> bool {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, "0"));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    // 20 characters always fit the broker's 96-bit decimal.
    value.len() <= 20
        && digits(whole)
        && digits(fraction)
        && (whole == "0" || !whole.starts_with('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_STATE: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn approval<O>(operation: O) -> CopierApproval<O> {
        CopierApproval {
            request_id: Uuid::from_bytes([1; 16]),
            nonce_hex: "02".repeat(32),
            user_id: Uuid::from_bytes([3; 16]),
            device_id: Uuid::from_bytes([4; 16]),
            issued_at: 1,
            expires_at: 121,
            operation,
        }
    }

    // Fixed vectors for the Swift, Kotlin and desktop clients: the canonical
    // payload, and SHA-256 of the message to sign. The hashes were also
    // computed independently from the byte layout.
    const MANDATE_PAYLOAD: &str = r#"{"strategy_id":"dc-1234567890","mandate":{"environment":"production","expires_at_ms":1800000000000,"instruments":["BTCUSDT","XAUTUSDT"],"risk_per_trade_pct":"0.25","daily_loss_pct":"1","weekly_loss_pct":"2.0","max_open_positions":1,"max_trades_per_day":10,"max_leverage":5,"sl_min_distance_pct":"0.2","sl_max_distance_pct":"10","tp_max_distance_pct":"50","max_signal_age_ms":60000,"max_entry_deviation_bps":50,"slippage_bps":30,"stop_slippage_bps":100,"maintenance_margin_pct":"2.5","cooldown_after_losses":3,"cooldown_ms":14400000,"strategy":{"entry_mode":"market_if_inside","tp1_moves_sl_to_entry":true,"tp_allocation_pct":["50","25"],"trim_some":"move_sl_to_entry"}},"expected_state_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#;
    const MANDATE_MESSAGE_SHA256: &str =
        "b295958c52c3486f595b5a63f51d61e42a62a634e074fd38f098a3c6101d4803";
    const RESUME_PAYLOAD: &str = r#"{"environment":"simulation","expected_state_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#;
    const RESUME_MESSAGE_SHA256: &str =
        "569ad9189e5dd00c37a8dcb47263cd38f7fb65f1fd27292657759c63abf42214";
    const CONFIG_PAYLOAD: &str = r#"{"channel_id":"1234567890123456789","version":2,"config_sha256":"abababababababababababababababababababababababababababababababab","expected_state_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#;
    const CONFIG_MESSAGE_SHA256: &str =
        "0dee41c8967af69c48b132f76db83cc95d566c37960a2552e4c9917b62b1fc94";

    /// Parses the payload, so the vector also proves the wire format.
    fn check<O>(payload: &str, message_sha256: &str) -> CopierApproval<O>
    where
        O: CopierOperation + serde::de::DeserializeOwned,
    {
        let approval = approval(serde_json::from_str::<O>(payload).unwrap());
        assert_eq!(approval.canonical_payload().unwrap(), payload.as_bytes());
        let message = approval.message().unwrap();
        assert_eq!(&message[30..30 + O::ACTION.len()], O::ACTION.as_bytes());
        assert_eq!(hex::encode(Sha256::digest(message)), message_sha256);
        approval
    }

    #[test]
    fn fixed_vectors() {
        check::<MandateOperation>(MANDATE_PAYLOAD, MANDATE_MESSAGE_SHA256);
        check::<ResumeOperation>(RESUME_PAYLOAD, RESUME_MESSAGE_SHA256);
        check::<ConfigOperation>(CONFIG_PAYLOAD, CONFIG_MESSAGE_SHA256);
    }

    #[test]
    fn signed_request_has_whole_second_times_and_a_full_signature() {
        let approval = check::<ResumeOperation>(RESUME_PAYLOAD, RESUME_MESSAGE_SHA256);
        let request = approval.signed_request(&"ab".repeat(64)).unwrap();
        assert_eq!(request["issued_at"], "1970-01-01T00:00:01Z");
        assert_eq!(request["expires_at"], "1970-01-01T00:02:01Z");
        for bad in [
            "",
            "ab",
            &"zz".repeat(64),
            &"AB".repeat(64),
            &"ab".repeat(65),
        ] {
            assert!(approval.signed_request(bad).is_err());
        }
        let mut long = approval;
        long.expires_at = 302;
        assert!(long.message().is_err());
    }

    #[test]
    fn only_plain_decimals_are_signed() {
        for ok in ["0", "1", "10", "0.25", "2.0", "100"] {
            assert!(is_plain_decimal(ok), "{ok}");
        }
        for bad in [
            "",
            ".",
            ".5",
            "5.",
            "+1",
            "-1",
            "01",
            "00.5",
            "1e2",
            "1,5",
            " 1",
            "1.2.3",
            "1_0",
            "0.1234567890123456789",
        ] {
            assert!(!is_plain_decimal(bad), "{bad:?}");
        }
        let mut approval = check::<MandateOperation>(MANDATE_PAYLOAD, MANDATE_MESSAGE_SHA256);
        approval.operation.mandate.strategy.tp_allocation_pct[1] = "+25".into();
        assert!(approval.message().is_err());
    }

    #[test]
    fn mandate_names_follow_the_broker_rules() {
        let approval = check::<MandateOperation>(MANDATE_PAYLOAD, MANDATE_MESSAGE_SHA256);
        for bad in ["", "Alpha", "a b", "a/b", "\u{e4}", &"a".repeat(65)] {
            let mut changed = approval.clone();
            changed.operation.strategy_id = bad.into();
            assert_eq!(changed.message(), Err("invalid strategy id"), "{bad:?}");
        }
        // The last one has a Cyrillic letter that looks like a B.
        for bad in ["", "btcusdt", "BTC-USDT", &"A".repeat(33), "\u{412}TCUSDT"] {
            let mut changed = approval.clone();
            changed.operation.mandate.instruments[1] = bad.into();
            assert_eq!(
                changed.message(),
                Err("invalid mandate instrument"),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn config_operation_hashes_the_given_bytes() {
        let operation =
            |config: &[u8]| ConfigOperation::new("1".into(), 1, config, NO_STATE.into());
        assert_eq!(operation(b"").config_sha256, NO_STATE);
        assert_ne!(operation(b"{}"), operation(b"{ }"));
        assert!(approval(operation(b"{}")).message().is_ok());
    }

    #[test]
    fn malformed_operations_are_refused() {
        type Change = fn(&mut CopierConfigApproval);
        let changes: [Change; 10] = [
            |a| a.operation.config_sha256.make_ascii_uppercase(),
            |a| a.operation.expected_state_sha256.make_ascii_uppercase(),
            |a| a.nonce_hex = "AB".repeat(32),
            |a| a.operation.channel_id = String::new(),
            |a| a.operation.channel_id = "12a".into(),
            |a| a.operation.channel_id = "1".repeat(21),
            |a| a.operation.version = 0,
            |a| a.operation.config_sha256.truncate(62),
            |a| a.operation.expected_state_sha256.truncate(62),
            |a| a.nonce_hex.truncate(62),
        ];
        let approval = check::<ConfigOperation>(CONFIG_PAYLOAD, CONFIG_MESSAGE_SHA256);
        for (i, change) in changes.into_iter().enumerate() {
            let mut bad = approval.clone();
            change(&mut bad);
            assert!(bad.message().is_err(), "change {i}");
        }
        let extra = CONFIG_PAYLOAD.replace("\"version\"", "\"force\":true,\"version\"");
        assert!(serde_json::from_str::<ConfigOperation>(&extra).is_err());
        assert_eq!(approval.operation.expected_state_sha256, NO_STATE);
    }
}
