//! Platform-neutral Jarvis v1 client protocol.
//!
//! This crate contains wire shapes and deterministic protocol helpers only.
//! Networking, secure storage, biometrics, and UI policy remain owned by each
//! platform application.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

pub mod account;
pub mod copier;
pub mod model_control;
pub mod realtime;
pub mod speech;

pub const PROTOCOL_VERSION: u16 = 1;
pub const PAIRING_APPROVAL_DOMAIN: &[u8] = b"jarvis-device-pairing-v1\0";
pub const AGENT_APPROVAL_DOMAIN: &[u8] = b"jarvis/agent-approval/v1\0";
pub const LOGIN_DOMAIN: &[u8] = b"jarvis-login-v1\0";
pub const UNLOCK_APPROVAL_DOMAIN: &[u8] = b"jarvis-unlock-approval-v1\0";
pub const UNLOCK_CODE_DOMAIN: &[u8] = b"jarvis-unlock-code-v1\0";
pub const MEME_STRATEGY_ENABLE_DOMAIN: &[u8] = b"jarvis-meme-strategy-enable-v1\0";
/// `message` value of the enable challenge for [`meme_strategy_enable_message`].
pub const MEME_STRATEGY_ENABLE_MESSAGE_V1: &str = "meme-strategy-enable-v1";
pub const MEME_COPY_WALLET_ENABLE_DOMAIN: &[u8] = b"jarvis-meme-copy-wallet-enable-v1\0";
/// `message` value of the enable challenge for [`meme_copy_wallet_enable_message`].
pub const MEME_COPY_WALLET_ENABLE_MESSAGE_V1: &str = "meme-copy-wallet-enable-v1";
/// `approval_message` value in `GET /v1/agent/pending` for [`agent_approval_message`].
pub const AGENT_APPROVAL_MESSAGE_V1: &str = "agent-approval-v1";
/// Largest stored action JSON (UTF-8 bytes) that `GET /v1/agent/pending` lists
/// as `action_json`. A larger action is listed without it, and a phone cannot
/// approve it: phones approve only what they can show in full.
pub const MAX_REVIEWABLE_ACTION_JSON_LEN: usize = 16 * 1024;
/// Agent action kinds (`action` in `GET /v1/agent/pending`) a phone may
/// approve: kinds whose whole effect is in the signed JSON. `git_commit` is
/// not one (it commits whatever the workspace holds when it runs). Any other
/// kind, including one added later, is refused on phones.
pub const MOBILE_APPROVABLE_AGENT_ACTIONS: [&str; 1] = ["write_file"];

pub const MAX_DEVICE_NAME_LEN: usize = 128;
pub const MAX_PLATFORM_LEN: usize = 32;
pub const ED25519_PUBLIC_KEY_HEX_LEN: usize = 64;
pub const ED25519_SIGNATURE_HEX_LEN: usize = 128;
pub const NONCE_HEX_LEN: usize = 64;
pub const MAX_CHAT_TURNS: usize = 500;
pub const MAX_CHAT_CONTENT_LEN: usize = 24_000;
pub const MAX_CHAT_PAYLOAD_LEN: usize = 128_000;

pub fn bounded_text(value: &str, max_len: usize) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed.len() <= max_len
}

pub fn is_hex_of_len(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("invalid pairing approval")]
    InvalidPairingApproval,
    #[error("invalid agent approval")]
    InvalidAgentApproval,
    #[error("invalid challenge nonce")]
    InvalidChallenge,
    #[error("pairing fingerprint does not match the candidate key")]
    PairingFingerprintMismatch,
    #[error("invalid strategy enable approval")]
    InvalidStrategyEnable,
    #[error("invalid copy wallet enable approval")]
    InvalidCopyWalletEnable,
}

/// The pairing fingerprint of a raw 32-byte Ed25519 public key: lowercase hex
/// SHA-256, as `jarvis devices` prints it. A candidate shows it for its own
/// key; an approver shows [`PairingRequestItem::verified_fingerprint`].
pub fn key_fingerprint(public_key: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(public_key))
}

/// Canonical v1 bytes a device signs to log in with one challenge. The domain
/// and the bound challenge and device ids keep a login proof from doubling as
/// an unlock approval or any other signature.
pub fn login_message(
    challenge_id: Uuid,
    device_id: Uuid,
    nonce: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    challenge_message(LOGIN_DOMAIN, challenge_id, device_id, nonce)
}

/// Canonical v1 bytes the approving device signs for one unlock request.
pub fn unlock_approval_message(
    request_id: Uuid,
    approver_device_id: Uuid,
    nonce: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    challenge_message(
        UNLOCK_APPROVAL_DOMAIN,
        request_id,
        approver_device_id,
        nonce,
    )
}

/// Number-matching code (0..=99, always shown as two digits: 0 is "00") for
/// one unlock request. The requesting device shows it and the approver must
/// pick it before approving. Both sides derive it from the request id and the
/// server-generated nonce they already hold.
pub fn unlock_code(request_id: Uuid, nonce: &[u8]) -> Result<u8, ProtocolError> {
    if nonce.len() != 32 {
        return Err(ProtocolError::InvalidChallenge);
    }
    let digest = Sha256::new()
        .chain_update(UNLOCK_CODE_DOMAIN)
        .chain_update(request_id.as_bytes())
        .chain_update(nonce)
        .finalize();
    Ok((u16::from_be_bytes([digest[0], digest[1]]) % 100) as u8)
}

fn challenge_message(
    domain: &[u8],
    id: Uuid,
    device_id: Uuid,
    nonce: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    if nonce.len() != 32 {
        return Err(ProtocolError::InvalidChallenge);
    }
    let mut message = Vec::with_capacity(domain.len() + 64);
    message.extend_from_slice(domain);
    message.extend_from_slice(id.as_bytes());
    message.extend_from_slice(device_id.as_bytes());
    message.extend_from_slice(nonce);
    Ok(message)
}

/// Canonical, domain-separated v1 bytes signed by a pairing approver.
pub fn pairing_approval_message(
    request_id: Uuid,
    nonce: &[u8],
    candidate_public_key: &[u8],
    user_id: Uuid,
    approver_device_id: Uuid,
    expires_at: OffsetDateTime,
) -> Result<Vec<u8>, ProtocolError> {
    if nonce.len() != 32 || candidate_public_key.len() != 32 {
        return Err(ProtocolError::InvalidPairingApproval);
    }
    let mut message = Vec::with_capacity(PAIRING_APPROVAL_DOMAIN.len() + 120);
    message.extend_from_slice(PAIRING_APPROVAL_DOMAIN);
    message.extend_from_slice(request_id.as_bytes());
    message.extend_from_slice(nonce);
    message.extend_from_slice(candidate_public_key);
    message.extend_from_slice(user_id.as_bytes());
    message.extend_from_slice(approver_device_id.as_bytes());
    message.extend_from_slice(&expires_at.unix_timestamp().to_be_bytes());
    Ok(message)
}

/// Canonical, domain-separated v1 bytes a trusted device signs to approve one
/// pending agent action. `action_sha256` is the SHA-256 of the pending action's
/// stored canonical JSON (compact serde_json, UTF-8), exactly as hex-encoded in
/// `action_sha256` of `GET /v1/agent/pending`; the same list carries that JSON
/// as `action_json` (up to [`MAX_REVIEWABLE_ACTION_JSON_LEN`]), so an approver
/// can hash what it shows. Every field has a fixed width.
pub fn agent_approval_message(
    pending_id: Uuid,
    nonce: &[u8],
    action_sha256: &[u8],
    device_id: Uuid,
) -> Result<Vec<u8>, ProtocolError> {
    if nonce.len() != 32 || action_sha256.len() != 32 {
        return Err(ProtocolError::InvalidAgentApproval);
    }
    let mut message = Vec::with_capacity(AGENT_APPROVAL_DOMAIN.len() + 96);
    message.extend_from_slice(AGENT_APPROVAL_DOMAIN);
    message.extend_from_slice(pending_id.as_bytes());
    message.extend_from_slice(nonce);
    message.extend_from_slice(action_sha256);
    message.extend_from_slice(device_id.as_bytes());
    Ok(message)
}

/// Canonical, domain-separated v1 bytes the owner's device signs to enable
/// one paper strategy again. Bound to the strategy, the exact version it will
/// trade (`config_sha256` is the SHA-256 of that version's stored parameter
/// JSON, as hex-encoded in the enable challenge), the challenge nonce and the
/// signing device. `strategy_id` matches `^[a-z0-9-]{1,32}$` and is
/// length-prefixed; every other field has a fixed width.
pub fn meme_strategy_enable_message(
    strategy_id: &str,
    version: u32,
    config_sha256: &[u8],
    nonce: &[u8],
    device_id: Uuid,
) -> Result<Vec<u8>, ProtocolError> {
    let valid_id = (1..=32).contains(&strategy_id.len())
        && strategy_id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !valid_id || config_sha256.len() != 32 || nonce.len() != 32 {
        return Err(ProtocolError::InvalidStrategyEnable);
    }
    let mut message = Vec::with_capacity(MEME_STRATEGY_ENABLE_DOMAIN.len() + 117);
    message.extend_from_slice(MEME_STRATEGY_ENABLE_DOMAIN);
    message.push(strategy_id.len() as u8);
    message.extend_from_slice(strategy_id.as_bytes());
    message.extend_from_slice(&version.to_be_bytes());
    message.extend_from_slice(config_sha256);
    message.extend_from_slice(nonce);
    message.extend_from_slice(device_id.as_bytes());
    Ok(message)
}

/// Canonical, domain-separated v1 bytes the owner's device signs to enable
/// one paper copy wallet again (clear the owner's disable). Bound to the
/// wallet, the challenge nonce and the signing device. `address` is a
/// base58 Solana address of 32 to 44 characters and is length-prefixed;
/// every other field has a fixed width.
pub fn meme_copy_wallet_enable_message(
    address: &str,
    nonce: &[u8],
    device_id: Uuid,
) -> Result<Vec<u8>, ProtocolError> {
    let valid_address = (32..=44).contains(&address.len())
        && address
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() && !b"0OIl".contains(&b));
    if !valid_address || nonce.len() != 32 {
        return Err(ProtocolError::InvalidCopyWalletEnable);
    }
    let mut message = Vec::with_capacity(MEME_COPY_WALLET_ENABLE_DOMAIN.len() + 93);
    message.extend_from_slice(MEME_COPY_WALLET_ENABLE_DOMAIN);
    message.push(address.len() as u8);
    message.extend_from_slice(address.as_bytes());
    message.extend_from_slice(nonce);
    message.extend_from_slice(device_id.as_bytes());
    Ok(message)
}

// Auth and enrollment wire DTOs.

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentRequest {
    pub name: String,
    pub platform: String,
    pub public_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentResponse {
    pub user_id: Uuid,
    pub device_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChallengeRequest {
    pub device_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeResponse {
    pub challenge_id: Uuid,
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginRequest {
    pub device_id: Uuid,
    pub challenge_id: Uuid,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginResponse {
    pub token: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMeResponse {
    pub user_id: Uuid,
    pub device_id: Uuid,
}

// Pairing wire DTOs.

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingCreateResponse {
    pub request_id: Uuid,
    pub nonce: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingRequestItem {
    pub id: Uuid,
    pub device_name: String,
    pub platform: String,
    /// Legacy 16-hex prefix of `fingerprint_full`.
    pub fingerprint: String,
    pub nonce: String,
    pub candidate_public_key: String,
    pub created_at: i64,
    pub expires_at: i64,
    /// Lowercase hex SHA-256 of the candidate key; absent from older Cores.
    /// Display [`Self::verified_fingerprint`], never this field.
    #[serde(default)]
    pub fingerprint_full: Option<String>,
    // Unauthenticated hints from the candidate; null when unknown.
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

impl PairingRequestItem {
    /// The fingerprint an approver must display: computed locally from
    /// `candidate_public_key`, the key [`pairing_approval_message`] binds, so
    /// the owner compares exactly what the signature approves. Apps must never
    /// show the server's `fingerprint` or `fingerprint_full` instead; either
    /// one disagreeing with the key is an error, not a display choice.
    pub fn verified_fingerprint(&self) -> Result<String, ProtocolError> {
        let key = hex::decode(&self.candidate_public_key)
            .ok()
            .filter(|key| key.len() == 32)
            .ok_or(ProtocolError::InvalidPairingApproval)?;
        let fingerprint = key_fingerprint(&key);
        if fingerprint.get(..16) != Some(self.fingerprint.as_str())
            || self
                .fingerprint_full
                .as_deref()
                .is_some_and(|full| full != fingerprint)
        {
            return Err(ProtocolError::PairingFingerprintMismatch);
        }
        Ok(fingerprint)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingRequestsResponse {
    pub requests: Vec<PairingRequestItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PairingStatus {
    Pending,
    Approved,
    Denied,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingStatusResponse {
    pub status: PairingStatus,
    pub device_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingApproveRequest {
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequest {
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResponse {
    pub status: String,
}

// Device wire DTOs.

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceItem {
    pub id: Uuid,
    pub name: String,
    pub platform: String,
    pub status: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicesResponse {
    pub devices: Vec<DeviceItem>,
}

// Chat and conversation wire DTOs.

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurn {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub messages: Vec<ChatTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatResponse {
    pub reply: String,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_reason: Option<String>,
    pub stop_reason: Option<String>,
    pub conversation_id: Uuid,
    pub conversation_title: String,
    pub new_topic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationSummary {
    pub id: Uuid,
    pub title: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationsResponse {
    pub conversations: Vec<ConversationSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationMessage {
    pub role: String,
    pub content: String,
    pub model: Option<String>,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationResponse {
    pub id: Uuid,
    pub title: String,
    pub messages: Vec<ConversationMessage>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixed login and unlock vectors for the Swift and Kotlin clients.
    #[test]
    fn login_and_unlock_v1_match_golden_bytes() {
        let id = Uuid::parse_str("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        let device = Uuid::parse_str("ffeeddcc-bbaa-9988-7766-554433221100").unwrap();
        let nonce: Vec<u8> = (0_u8..32).collect();
        let tail = concat!(
            "00112233445566778899aabbccddeeff",
            "ffeeddccbbaa99887766554433221100",
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
        );
        assert_eq!(
            hex::encode(login_message(id, device, &nonce).unwrap()),
            format!("6a61727669732d6c6f67696e2d763100{tail}")
        );
        assert_eq!(
            hex::encode(unlock_approval_message(id, device, &nonce).unwrap()),
            format!("6a61727669732d756e6c6f636b2d617070726f76616c2d763100{tail}")
        );
        assert_ne!(
            login_message(id, device, &nonce).unwrap(),
            unlock_approval_message(id, device, &nonce).unwrap()
        );
        assert_eq!(
            login_message(id, device, &nonce[..31]),
            Err(ProtocolError::InvalidChallenge)
        );
    }

    /// Fixed strategy-enable vector for the Swift and Kotlin clients.
    #[test]
    fn meme_strategy_enable_v1_matches_golden_bytes() {
        let device = Uuid::parse_str("ffeeddcc-bbaa-9988-7766-554433221100").unwrap();
        let nonce: Vec<u8> = (0_u8..32).collect();
        let sha = [0xab_u8; 32];
        let message = meme_strategy_enable_message("b-base", 1_000_002, &sha, &nonce, device);
        assert_eq!(
            hex::encode(message.unwrap()),
            concat!(
                "6a61727669732d6d656d652d73747261746567792d656e61626c652d763100",
                "06",
                "622d62617365",
                "000f4242",
                "abababababababababababababababababababababababababababababababab",
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
                "ffeeddccbbaa99887766554433221100"
            )
        );
        for (id, sha, nonce) in [
            ("", &sha[..], &nonce[..]),
            ("B-base", &sha[..], &nonce[..]),
            (&"a".repeat(33), &sha[..], &nonce[..]),
            ("b-base", &sha[..31], &nonce[..]),
            ("b-base", &sha[..], &nonce[..31]),
        ] {
            assert_eq!(
                meme_strategy_enable_message(id, 1, sha, nonce, device),
                Err(ProtocolError::InvalidStrategyEnable)
            );
        }
    }

    /// Fixed copy-wallet-enable vector for the Swift and Kotlin clients.
    #[test]
    fn meme_copy_wallet_enable_v1_matches_golden_bytes() {
        let device = Uuid::parse_str("ffeeddcc-bbaa-9988-7766-554433221100").unwrap();
        let nonce: Vec<u8> = (0_u8..32).collect();
        let address = "So11111111111111111111111111111111111111112";
        let message = meme_copy_wallet_enable_message(address, &nonce, device);
        assert_eq!(
            hex::encode(message.unwrap()),
            concat!(
                "6a61727669732d6d656d652d636f70792d77616c6c65742d656e61626c652d763100",
                "2b",
                "536f3131313131313131313131313131313131313131313131313131313131313131313131313131313132",
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
                "ffeeddccbbaa99887766554433221100"
            )
        );
        let long = "1".repeat(45);
        for (address, nonce) in [
            ("", &nonce[..]),
            ("So1111111111111111111111111111111111111111O", &nonce[..]),
            ("So111111111111111111111111111", &nonce[..]),
            (long.as_str(), &nonce[..]),
            (address, &nonce[..31]),
        ] {
            assert_eq!(
                meme_copy_wallet_enable_message(address, nonce, device),
                Err(ProtocolError::InvalidCopyWalletEnable)
            );
        }
    }

    /// Fixed unlock-code vectors shared with the TypeScript, Swift and Kotlin clients.
    #[test]
    fn unlock_code_v1_matches_golden_vectors() {
        let first = Uuid::parse_str("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        let second = Uuid::parse_str("ffeeddcc-bbaa-9988-7766-554433221100").unwrap();
        let nonce: Vec<u8> = (0_u8..32).collect();
        assert_eq!(unlock_code(first, &nonce), Ok(89));
        assert_eq!(unlock_code(second, &[0x0b; 32]), Ok(0));
        assert_eq!(
            unlock_code(first, &nonce[..31]),
            Err(ProtocolError::InvalidChallenge)
        );
    }

    #[test]
    fn approver_fingerprint_is_computed_from_the_signed_key() {
        let key = [7_u8; 32];
        let full = key_fingerprint(&key);
        assert!(is_hex_of_len(&full, 64) && full == full.to_lowercase());
        let item = |fingerprint: &str, full: Option<&str>, key: &str| PairingRequestItem {
            id: Uuid::nil(),
            device_name: "candidate".into(),
            platform: "ios".into(),
            fingerprint: fingerprint.into(),
            nonce: "00".repeat(32),
            candidate_public_key: key.into(),
            created_at: 0,
            expires_at: 0,
            fingerprint_full: full.map(str::to_owned),
            ip: None,
            user_agent: None,
            app_version: None,
            model: None,
        };
        let key_hex = hex::encode(key);
        assert_eq!(
            item(&full[..16], Some(&full), &key_hex).verified_fingerprint(),
            Ok(full.clone())
        );
        // An older Core sends no full fingerprint; the prefix still must match.
        assert_eq!(
            item(&full[..16], None, &key_hex).verified_fingerprint(),
            Ok(full.clone())
        );
        let other = key_fingerprint(&[8; 32]);
        for (prefix, server_full) in [
            (&other[..16], Some(full.as_str())),
            (&full[..16], Some(other.as_str())),
        ] {
            assert_eq!(
                item(prefix, server_full, &key_hex).verified_fingerprint(),
                Err(ProtocolError::PairingFingerprintMismatch)
            );
        }
        for bad_key in ["", "zz", &"07".repeat(31)] {
            assert_eq!(
                item(&full[..16], Some(&full), bad_key).verified_fingerprint(),
                Err(ProtocolError::InvalidPairingApproval)
            );
        }
    }

    #[test]
    fn pairing_approval_v1_matches_golden_bytes() {
        let request_id = Uuid::parse_str("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        let user_id = Uuid::parse_str("10213243-5465-7687-98a9-bacbdcedfe0f").unwrap();
        let approver = Uuid::parse_str("ffeeddcc-bbaa-9988-7766-554433221100").unwrap();
        let nonce: Vec<u8> = (0_u8..32).collect();
        let public_key: Vec<u8> = (32_u8..64).collect();
        let expires_at = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();

        let encoded = hex::encode(
            pairing_approval_message(
                request_id,
                &nonce,
                &public_key,
                user_id,
                approver,
                expires_at,
            )
            .unwrap(),
        );
        assert_eq!(
            encoded,
            concat!(
                "6a61727669732d6465766963652d70616972696e672d763100",
                "00112233445566778899aabbccddeeff",
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
                "202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",
                "102132435465768798a9bacbdcedfe0f",
                "ffeeddccbbaa99887766554433221100",
                "000000006b49d200"
            )
        );
    }

    /// Fixed agent approval vector for the Swift and Kotlin clients.
    #[test]
    fn agent_approval_v1_matches_golden_bytes() {
        use sha2::{Digest, Sha256};
        let action = br#"{"type":"write_file","path":"note.txt","content":"ok"}"#;
        let action_sha256 = Sha256::digest(action);
        assert_eq!(
            hex::encode(action_sha256),
            "8d2dd02e0f1e485d0be7f748f2fdd0d2160dd245b000ca1bff1ca15cd043dbe5"
        );
        let pending_id = Uuid::parse_str("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        let device_id = Uuid::parse_str("ffeeddcc-bbaa-9988-7766-554433221100").unwrap();
        let nonce: Vec<u8> = (0_u8..32).collect();
        let message =
            agent_approval_message(pending_id, &nonce, &action_sha256, device_id).unwrap();
        assert_eq!(
            hex::encode(&message),
            concat!(
                "6a61727669732f6167656e742d617070726f76616c2f763100",
                "00112233445566778899aabbccddeeff",
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
                "8d2dd02e0f1e485d0be7f748f2fdd0d2160dd245b000ca1bff1ca15cd043dbe5",
                "ffeeddccbbaa99887766554433221100"
            )
        );
        assert_ne!(message.len(), 32, "never a raw login/unlock nonce");
        for (nonce, hash) in [
            (&nonce[..31], &action_sha256[..]),
            (&nonce[..], &[0_u8; 31][..]),
        ] {
            assert_eq!(
                agent_approval_message(pending_id, nonce, hash, device_id),
                Err(ProtocolError::InvalidAgentApproval)
            );
        }
    }

    #[test]
    fn v1_login_json_matches_golden_shape() {
        let request = LoginRequest {
            device_id: Uuid::parse_str("00112233-4455-6677-8899-aabbccddeeff").unwrap(),
            challenge_id: Uuid::parse_str("10213243-5465-7687-98a9-bacbdcedfe0f").unwrap(),
            signature: "ab".repeat(64),
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            format!(
                "{{\"device_id\":\"00112233-4455-6677-8899-aabbccddeeff\",\"challenge_id\":\"10213243-5465-7687-98a9-bacbdcedfe0f\",\"signature\":\"{}\"}}",
                "ab".repeat(64)
            )
        );
    }

    #[test]
    fn validation_preserves_v1_byte_and_hex_rules() {
        assert!(bounded_text("iPhone", MAX_DEVICE_NAME_LEN));
        assert!(!bounded_text("   ", MAX_DEVICE_NAME_LEN));
        assert!(!bounded_text(
            &"x".repeat(MAX_DEVICE_NAME_LEN + 1),
            MAX_DEVICE_NAME_LEN
        ));
        assert!(is_hex_of_len(&"aB".repeat(32), ED25519_PUBLIC_KEY_HEX_LEN));
        assert!(!is_hex_of_len(&"z".repeat(64), ED25519_PUBLIC_KEY_HEX_LEN));
    }

    #[test]
    fn request_dtos_keep_v1_unknown_field_policy() {
        let enrollment = r#"{"name":"Phone","platform":"ios","public_key":"00","extra":true}"#;
        assert!(serde_json::from_str::<EnrollmentRequest>(enrollment).is_err());

        let chat = r#"{"messages":[],"future_field":true}"#;
        assert!(serde_json::from_str::<ChatRequest>(chat).is_ok());
    }
}
