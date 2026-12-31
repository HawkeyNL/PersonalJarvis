//! Owner approvals the broker verifies itself.
//!
//! The signed bytes are those of the privileged config broker
//! (`jarvis_client_core::model_control::approval_message`): a domain tag, the
//! action, SHA-256 of the compact JSON of the typed operation, request id,
//! nonce, user, device, issue and expiry time (at most five minutes apart)
//! and the SHA-256 of the broker state the owner saw. The copier actions
//! (`copier.*`) are disjoint from every other broker's closed action set, so a
//! signature for one broker can never be accepted by another.
//!
//! The public key comes only from the pinned device key file, which systemd
//! hands the broker read-only (`LoadCredential=`); the broker has no database
//! access and never trusts a key sent with a request. Single use is enforced
//! by the state store ([`crate::state`]) in the same atomic write that applies
//! the change.

use std::collections::BTreeMap;

use jarvis_copier_risk::{Environment, Mandate};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{BrokerError, StrategyId};

pub const ACTION_SET_MANDATE: &str = "copier.set_mandate";
pub const ACTION_RESUME: &str = "copier.resume";
/// Same format and limit as the other brokers' pinned key file.
pub const MAX_PINNED_KEYS_BYTES: u64 = 64 * 1024;
pub(crate) const CLOCK_SKEW: time::Duration = time::Duration::seconds(30);

/// What one signed approval allows.
pub trait Grant: Serialize {
    const ACTION: &'static str;
    fn expected_state_sha256(&self) -> &str;
}

/// Enable a strategy or replace its mandate (which may loosen limits).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MandateGrant {
    pub strategy_id: StrategyId,
    pub mandate: Mandate,
    /// The strategy's `mandate_sha256` from Status, or SHA-256 of nothing
    /// for a new strategy.
    pub expected_state_sha256: String,
}

impl Grant for MandateGrant {
    const ACTION: &'static str = ACTION_SET_MANDATE;
    fn expected_state_sha256(&self) -> &str {
        &self.expected_state_sha256
    }
}

/// Lift the halt of one environment that the owner saw, and no later one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeGrant {
    pub environment: Environment,
    /// That environment's `halt_sha256` from Status.
    pub expected_state_sha256: String,
}

impl Grant for ResumeGrant {
    const ACTION: &'static str = ACTION_RESUME;
    fn expected_state_sha256(&self) -> &str {
        &self.expected_state_sha256
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedRequest<G> {
    pub request_id: Uuid,
    pub nonce_hex: String,
    pub user_id: Uuid,
    pub device_id: Uuid,
    /// RFC 3339 in whole seconds, like `expires_at`: the signature covers
    /// seconds only, so a fraction is refused.
    #[serde(with = "time::serde::rfc3339")]
    pub issued_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    pub operation: G,
    pub signature_hex: String,
}

impl<G: Grant> SignedRequest<G> {
    /// The exact bytes the owner device signs.
    pub fn message(&self) -> Result<Vec<u8>, BrokerError> {
        let nonce = hex32(&self.nonce_hex)?;
        let state = self.expected_state()?;
        let payload =
            serde_json::to_vec(&self.operation).map_err(|_| BrokerError::InvalidApproval)?;
        let payload: [u8; 32] = Sha256::digest(payload).into();
        jarvis_client_core::model_control::approval_message(
            G::ACTION,
            &payload,
            self.request_id,
            &nonce,
            self.user_id,
            self.device_id,
            self.issued_at,
            self.expires_at,
            &state,
        )
        .map_err(|_| BrokerError::InvalidApproval)
    }

    pub fn expected_state(&self) -> Result<[u8; 32], BrokerError> {
        hex32(self.operation.expected_state_sha256())
    }

    /// Time window, format and signature against the pinned key of the
    /// signing device. Replay and state checks follow in the state store.
    pub fn verify(&self, keys: &PinnedKeys, now: OffsetDateTime) -> Result<(), BrokerError> {
        // The signature covers whole seconds only; a fraction would be an
        // unsigned part of the window and of the replay cut-off.
        if self.issued_at.nanosecond() != 0 || self.expires_at.nanosecond() != 0 {
            return Err(BrokerError::InvalidApproval);
        }
        if now >= self.expires_at || now < self.issued_at - CLOCK_SKEW {
            return Err(BrokerError::ApprovalExpired);
        }
        let message = self.message()?;
        let key = keys
            .get(self.device_id)
            .ok_or(BrokerError::DeviceNotTrusted)?;
        let signature: [u8; 64] = hex::decode(&self.signature_hex)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(BrokerError::InvalidApproval)?;
        let key = ed25519_dalek::VerifyingKey::from_bytes(key)
            .map_err(|_| BrokerError::InvalidSignature)?;
        key.verify_strict(&message, &ed25519_dalek::Signature::from_bytes(&signature))
            .map_err(|_| BrokerError::InvalidSignature)
    }
}

fn hex32(value: &str) -> Result<[u8; 32], BrokerError> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(value, &mut bytes).map_err(|_| BrokerError::InvalidApproval)?;
    Ok(bytes)
}

/// Owner device keys pinned by the root `jarvis` CLI: one
/// `<device-id> <public-key>` per line, a lowercase hyphenated UUID and the
/// lowercase hex Ed25519 key. Blank lines and `#` comments are allowed;
/// anything else rejects the whole file. The format is that of
/// `jarvis_privileged::trusted_keys`, re-implemented here so the broker does
/// not link the database client; a test checks both parsers agree.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PinnedKeys(BTreeMap<Uuid, [u8; 32]>);

impl PinnedKeys {
    pub fn parse(raw: &[u8]) -> Option<Self> {
        if raw.len() as u64 > MAX_PINNED_KEYS_BYTES {
            return None;
        }
        let mut keys = BTreeMap::new();
        // Not `lines()`: a CR is malformed, not a line ending.
        for line in std::str::from_utf8(raw).ok()?.split('\n') {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (id, key) = line.split_once(' ')?;
            let device_id = Uuid::parse_str(id).ok()?;
            if device_id.hyphenated().to_string() != id
                || key.len() != 64
                || !key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return None;
            }
            let mut bytes = [0; 32];
            hex::decode_to_slice(key, &mut bytes).ok()?;
            if keys.insert(device_id, bytes).is_some() {
                return None;
            }
        }
        Some(Self(keys))
    }

    pub fn get(&self, device_id: Uuid) -> Option<&[u8; 32]> {
        self.0.get(&device_id)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    pub(crate) const NO_STATE: &str =
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    pub(crate) fn device() -> (SigningKey, Uuid, PinnedKeys) {
        let key = SigningKey::from_bytes(&[9; 32]);
        let device_id = Uuid::from_bytes([4; 16]);
        let line = format!(
            "{device_id} {}\n",
            hex::encode(key.verifying_key().as_bytes())
        );
        (key, device_id, PinnedKeys::parse(line.as_bytes()).unwrap())
    }

    pub(crate) fn sign<G: Grant>(
        key: &SigningKey,
        device_id: Uuid,
        operation: G,
        issued_at: OffsetDateTime,
    ) -> SignedRequest<G> {
        let mut request = SignedRequest {
            request_id: Uuid::now_v7(),
            nonce_hex: hex::encode(rand_bytes()),
            user_id: Uuid::from_bytes([3; 16]),
            device_id,
            issued_at,
            expires_at: issued_at + time::Duration::minutes(5),
            operation,
            signature_hex: String::new(),
        };
        resign(key, &mut request);
        request
    }

    pub(crate) fn resign<G: Grant>(key: &SigningKey, request: &mut SignedRequest<G>) {
        request.signature_hex = hex::encode(key.sign(&request.message().unwrap()).to_bytes());
    }

    fn rand_bytes() -> [u8; 32] {
        *Uuid::now_v7().as_bytes().repeat(2).first_chunk().unwrap()
    }

    pub(crate) fn mandate_grant(
        strategy: &str,
        environment: Environment,
        expires_at_ms: u64,
        expected: &str,
    ) -> MandateGrant {
        MandateGrant {
            strategy_id: StrategyId::try_from(strategy.to_string()).unwrap(),
            mandate: Mandate::with_defaults(environment, expires_at_ms, vec!["BTCUSDT".into()]),
            expected_state_sha256: expected.into(),
        }
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
    }

    #[test]
    fn a_pinned_device_signature_verifies() {
        let (key, device_id, keys) = device();
        let grant = mandate_grant("alpha", Environment::Simulation, 1, NO_STATE);
        let request = sign(&key, device_id, grant, now());
        assert_eq!(request.verify(&keys, now()), Ok(()));
        // Round trip through the wire format keeps the signed bytes.
        let wire = serde_json::to_string(&request).unwrap();
        let back: SignedRequest<MandateGrant> = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.verify(&keys, now()), Ok(()));
    }

    #[test]
    fn tampering_or_another_key_fails() {
        let (key, device_id, keys) = device();
        let grant = mandate_grant("alpha", Environment::Simulation, 1, NO_STATE);
        let request = sign(&key, device_id, grant, now());

        let mut looser = request.clone();
        looser.operation.mandate.max_leverage = 20;
        assert_eq!(
            looser.verify(&keys, now()),
            Err(BrokerError::InvalidSignature)
        );
        let mut live = request.clone();
        live.operation.mandate.environment = Environment::Production;
        assert_eq!(
            live.verify(&keys, now()),
            Err(BrokerError::InvalidSignature)
        );
        let mut other = request.clone();
        other.operation.strategy_id = StrategyId::try_from("beta".to_string()).unwrap();
        assert_eq!(
            other.verify(&keys, now()),
            Err(BrokerError::InvalidSignature)
        );
        let mut later = request.clone();
        later.expires_at -= time::Duration::seconds(1);
        assert_eq!(
            later.verify(&keys, now()),
            Err(BrokerError::InvalidSignature)
        );

        let stranger = SigningKey::from_bytes(&[1; 32]);
        let forged = sign(
            &stranger,
            device_id,
            request.operation.clone(),
            request.issued_at,
        );
        assert_eq!(
            forged.verify(&keys, now()),
            Err(BrokerError::InvalidSignature)
        );
        let unknown = sign(&key, Uuid::from_bytes([5; 16]), request.operation, now());
        assert_eq!(
            unknown.verify(&keys, now()),
            Err(BrokerError::DeviceNotTrusted)
        );
        assert_eq!(
            sign(
                &key,
                device_id,
                ResumeGrant {
                    environment: Environment::Simulation,
                    expected_state_sha256: NO_STATE.into()
                },
                now()
            )
            .verify(&PinnedKeys::default(), now()),
            Err(BrokerError::DeviceNotTrusted)
        );
    }

    #[test]
    fn expired_early_or_overlong_approvals_fail() {
        let (key, device_id, keys) = device();
        let grant = ResumeGrant {
            environment: Environment::Simulation,
            expected_state_sha256: NO_STATE.into(),
        };
        let request = sign(&key, device_id, grant, now());
        assert_eq!(
            request.verify(&keys, request.expires_at),
            Err(BrokerError::ApprovalExpired)
        );
        assert_eq!(
            request.verify(&keys, now() - time::Duration::seconds(31)),
            Err(BrokerError::ApprovalExpired)
        );
        assert_eq!(
            request.verify(&keys, now() - time::Duration::seconds(29)),
            Ok(())
        );
        // A lifetime above five minutes is refused even when signed.
        let mut long = request.clone();
        long.expires_at = long.issued_at + time::Duration::minutes(6);
        long.signature_hex = hex::encode(key.sign(b"unused").to_bytes());
        assert!(long.message().is_err());
        assert_eq!(long.verify(&keys, now()), Err(BrokerError::InvalidApproval));
        // Sub-second times are not covered by the signature: refused, even
        // when the signed bytes are unchanged.
        let mut fractional = request.clone();
        fractional.issued_at += time::Duration::milliseconds(500);
        assert_eq!(fractional.message(), request.message());
        assert_eq!(
            fractional.verify(&keys, now()),
            Err(BrokerError::InvalidApproval)
        );
        let mut fractional = request.clone();
        fractional.expires_at -= time::Duration::milliseconds(1);
        assert_eq!(
            fractional.verify(&keys, now()),
            Err(BrokerError::InvalidApproval)
        );
    }

    #[test]
    fn malformed_hex_fields_fail_closed() {
        let (key, device_id, keys) = device();
        let grant = ResumeGrant {
            environment: Environment::Simulation,
            expected_state_sha256: NO_STATE.into(),
        };
        let request = sign(&key, device_id, grant, now());
        type Change = fn(&mut SignedRequest<ResumeGrant>);
        let changes: [Change; 5] = [
            |r| r.nonce_hex.truncate(62),
            |r| r.nonce_hex = "zz".repeat(32),
            |r| r.signature_hex.truncate(126),
            |r| r.signature_hex = String::new(),
            |r| r.operation.expected_state_sha256.truncate(10),
        ];
        for change in changes {
            let mut bad = request.clone();
            change(&mut bad);
            assert_eq!(bad.verify(&keys, now()), Err(BrokerError::InvalidApproval));
        }
    }

    #[test]
    fn actions_separate_resume_from_mandate_signatures() {
        let (key, device_id, _) = device();
        let resume = sign(
            &key,
            device_id,
            ResumeGrant {
                environment: Environment::Simulation,
                expected_state_sha256: NO_STATE.into(),
            },
            now(),
        );
        let message = resume.message().unwrap();
        assert!(message
            .windows(ACTION_RESUME.len())
            .any(|w| w == ACTION_RESUME.as_bytes()));
        assert!(!message
            .windows(ACTION_SET_MANDATE.len())
            .any(|w| w == ACTION_SET_MANDATE.as_bytes()));
    }

    /// Fixed vector for the app clients that will build these approvals.
    #[test]
    fn fixed_mandate_vector() {
        let grant = mandate_grant(
            "alpha",
            Environment::Simulation,
            1_800_000_000_000,
            NO_STATE,
        );
        let payload = serde_json::to_string(&grant).unwrap();
        assert_eq!(
            payload,
            r#"{"strategy_id":"alpha","mandate":{"environment":"simulation","expires_at_ms":1800000000000,"instruments":["BTCUSDT"],"risk_per_trade_pct":"1","daily_loss_pct":"3","weekly_loss_pct":"8","max_open_positions":3,"max_trades_per_day":10,"max_leverage":5,"sl_min_distance_pct":"0.2","sl_max_distance_pct":"10","tp_max_distance_pct":"50","max_signal_age_ms":60000,"max_entry_deviation_bps":50,"slippage_bps":30,"stop_slippage_bps":100,"maintenance_margin_pct":"2.5","cooldown_after_losses":3,"cooldown_ms":14400000,"strategy":{"entry_mode":"split","tp1_moves_sl_to_entry":true,"tp_allocation_pct":["50","50"],"trim_some":"move_sl_to_entry"}},"expected_state_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#
        );
        let request = SignedRequest {
            request_id: Uuid::from_bytes([1; 16]),
            nonce_hex: "02".repeat(32),
            user_id: Uuid::from_bytes([3; 16]),
            device_id: Uuid::from_bytes([4; 16]),
            issued_at: OffsetDateTime::from_unix_timestamp(1).unwrap(),
            expires_at: OffsetDateTime::from_unix_timestamp(121).unwrap(),
            operation: grant,
            signature_hex: String::new(),
        };
        assert_eq!(
            hex::encode(Sha256::digest(request.message().unwrap())),
            FIXED_MESSAGE_SHA256
        );
    }
    /// Also computed independently from the byte layout.
    const FIXED_MESSAGE_SHA256: &str =
        "3051a667dc22a9144f2ce86b464fe91daea48ac3757119f84dc69df8220fcfb7";

    #[test]
    fn pinned_key_parser_matches_the_privileged_brokers() {
        use jarvis_privileged::trusted_keys::TrustedDeviceKeys;
        let id = "0190f3a5-1111-7000-8000-000000000001";
        let key = "ab".repeat(32);
        let cases = [
            format!("{id} {key}\n"),
            format!("# comment\n\n{id} {key}"),
            format!("{id} {key}\r\n"),
            format!("{} {key}\n", id.to_uppercase()),
            format!("{} {key}\n", id.replace('-', "")),
            format!("{id} {}\n", key.to_uppercase()),
            format!("{id}  {key}\n"),
            format!("{id} {key} \n"),
            format!("{id} {}\n", &key[2..]),
            format!("{id} {key}\n{id} {key}\n"),
            format!(" {id} {key}\n"),
            "\u{feff}# bom\n".into(),
            String::new(),
            "x".repeat(MAX_PINNED_KEYS_BYTES as usize + 1),
        ];
        for case in cases {
            let ours = PinnedKeys::parse(case.as_bytes());
            let theirs = TrustedDeviceKeys::parse(case.as_bytes());
            assert_eq!(ours.is_some(), theirs.is_ok(), "{case:?}");
            if let (Some(ours), Ok(theirs)) = (ours, theirs) {
                let device = Uuid::parse_str(id).unwrap();
                assert_eq!(ours.get(device), theirs.get(device), "{case:?}");
            }
        }
    }
}
