//! Shared signing bytes for exact, owner-approved model policy mutations.
//! This module neither authenticates the owner nor executes an operation.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

/// Public, non-secret approval data. Native clients must verify local device and
/// origin binding, obtain fresh OS authentication, then sign `message()`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelToggleApproval {
    pub request_id: Uuid,
    pub nonce_hex: String,
    pub user_id: Uuid,
    pub device_id: Uuid,
    pub issued_at: i64,
    pub expires_at: i64,
    pub provider: String,
    pub model: String,
    pub enabled: bool,
    pub expected_policy_sha256: String,
}

// Field order is the existing broker v1 canonical payload order.
#[derive(Serialize)]
struct ToggleOperation<'a> {
    action: &'static str,
    provider: &'a str,
    model: &'a str,
    enabled: bool,
    expected_policy_sha256: &'a str,
}

impl ModelToggleApproval {
    fn operation(&self) -> ToggleOperation<'_> {
        ToggleOperation {
            action: "model_set_enabled",
            provider: &self.provider,
            model: &self.model,
            enabled: self.enabled,
            expected_policy_sha256: &self.expected_policy_sha256,
        }
    }

    pub fn message(&self) -> Result<Vec<u8>, &'static str> {
        if !matches!(
            self.provider.as_str(),
            "anthropic-api"
                | "openai-api"
                | "deepseek-api"
                | "xai-api"
                | "zai-api"
                | "ollama"
                | "ollama-cloud"
                | "openrouter-api"
                | "huggingface"
                | "claude-cli"
                | "codex-cli"
        ) || self.model.is_empty()
            || self.model.len() > 256
            || self.model.chars().any(char::is_control)
        {
            return Err("invalid model operation");
        }
        let state: [u8; 32] = hex::decode(&self.expected_policy_sha256)
            .map_err(|_| "invalid policy hash")?
            .try_into()
            .map_err(|_| "invalid policy hash")?;
        let nonce = hex::decode(&self.nonce_hex).map_err(|_| "invalid nonce")?;
        let payload = serde_json::to_vec(&self.operation()).map_err(|_| "invalid operation")?;
        approval_message(
            "model.set_enabled",
            &Sha256::digest(payload).into(),
            self.request_id,
            &nonce,
            self.user_id,
            self.device_id,
            OffsetDateTime::from_unix_timestamp(self.issued_at).map_err(|_| "invalid time")?,
            OffsetDateTime::from_unix_timestamp(self.expires_at).map_err(|_| "invalid time")?,
            &state,
        )
    }

    /// Produce only the narrow broker request, never arbitrary signed JSON.
    pub fn signed_request(&self, signature_hex: &str) -> Result<serde_json::Value, &'static str> {
        self.message()?;
        if hex::decode(signature_hex)
            .map_err(|_| "invalid signature")?
            .len()
            != 64
        {
            return Err("invalid signature");
        }
        let format = &time::format_description::well_known::Rfc3339;
        Ok(serde_json::json!({
            "request_id": self.request_id, "nonce_hex": self.nonce_hex,
            "user_id": self.user_id, "device_id": self.device_id,
            "issued_at": OffsetDateTime::from_unix_timestamp(self.issued_at).map_err(|_| "invalid time")?.format(format).map_err(|_| "invalid time")?,
            "expires_at": OffsetDateTime::from_unix_timestamp(self.expires_at).map_err(|_| "invalid time")?.format(format).map_err(|_| "invalid time")?,
            "operation": self.operation(), "signature_hex": signature_hex,
        }))
    }
}

/// The owner routing document exactly as signed. Field order and the omission
/// rules are part of the canonical payload: an absent tier is omitted, while
/// `paid_api` and `metered_after_subscription` are always written.
/// `research_web_search` is written last and only when `on` or `auto`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoutingDocument {
    pub version: u32,
    #[serde(default)]
    pub paid_api: PaidApi,
    #[serde(default)]
    pub tiers: RoutingTiers,
    #[serde(default, skip_serializing_if = "ResearchWebSearch::is_off")]
    pub research_web_search: ResearchWebSearch,
}

/// Owner opt-in for provider-hosted web search: `on` serves explicit
/// Research requests, `auto` also lets Core search after an answer.
/// Ordered from strictest to loosest, so a change to a greater value
/// (off -> on, off -> auto, on -> auto) is a loosening.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ResearchWebSearch {
    #[default]
    Off,
    On,
    Auto,
}

impl ResearchWebSearch {
    fn is_off(&self) -> bool {
        *self == Self::Off
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PaidApi {
    #[default]
    Allowed,
    Off,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoutingTiers {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cheap: Option<TierRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<TierRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard: Option<TierRoute>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TierRoute {
    pub chain: Vec<RouteEntry>,
    #[serde(default)]
    pub metered_after_subscription: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RouteEntry {
    pub provider: String,
    pub model: String,
}

/// Approval for `model.routing_set`: replace the whole routing document.
/// Core and the root broker validate the document and require every pair to
/// be discovered; this type only produces the exact bytes to sign.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRoutingApproval {
    pub request_id: Uuid,
    pub nonce_hex: String,
    pub user_id: Uuid,
    pub device_id: Uuid,
    pub issued_at: i64,
    pub expires_at: i64,
    pub routing: RoutingDocument,
    /// `routing_sha256` from `GET /v1/system/models`.
    pub expected_routing_sha256: String,
}

#[derive(Serialize)]
struct RoutingOperation<'a> {
    action: &'static str,
    routing: &'a RoutingDocument,
    expected_routing_sha256: &'a str,
}

impl ModelRoutingApproval {
    fn operation(&self) -> RoutingOperation<'_> {
        RoutingOperation {
            action: "model_routing_set",
            routing: &self.routing,
            expected_routing_sha256: &self.expected_routing_sha256,
        }
    }

    /// Canonical payload: compact serde_json of the operation (no whitespace,
    /// only `"` and `\\` escaped, `/` and non-ASCII written as UTF-8).
    pub fn canonical_payload(&self) -> Result<Vec<u8>, &'static str> {
        serde_json::to_vec(&self.operation()).map_err(|_| "invalid operation")
    }

    pub fn message(&self) -> Result<Vec<u8>, &'static str> {
        if self.routing.version != 1 {
            return Err("invalid routing operation");
        }
        let state: [u8; 32] = hex::decode(&self.expected_routing_sha256)
            .map_err(|_| "invalid routing hash")?
            .try_into()
            .map_err(|_| "invalid routing hash")?;
        let nonce = hex::decode(&self.nonce_hex).map_err(|_| "invalid nonce")?;
        approval_message(
            "model.routing_set",
            &Sha256::digest(self.canonical_payload()?).into(),
            self.request_id,
            &nonce,
            self.user_id,
            self.device_id,
            OffsetDateTime::from_unix_timestamp(self.issued_at).map_err(|_| "invalid time")?,
            OffsetDateTime::from_unix_timestamp(self.expires_at).map_err(|_| "invalid time")?,
            &state,
        )
    }

    /// Produce only the narrow broker request, never arbitrary signed JSON.
    pub fn signed_request(&self, signature_hex: &str) -> Result<serde_json::Value, &'static str> {
        self.message()?;
        if hex::decode(signature_hex)
            .map_err(|_| "invalid signature")?
            .len()
            != 64
        {
            return Err("invalid signature");
        }
        let format = &time::format_description::well_known::Rfc3339;
        Ok(serde_json::json!({
            "request_id": self.request_id, "nonce_hex": self.nonce_hex,
            "user_id": self.user_id, "device_id": self.device_id,
            "issued_at": OffsetDateTime::from_unix_timestamp(self.issued_at).map_err(|_| "invalid time")?.format(format).map_err(|_| "invalid time")?,
            "expires_at": OffsetDateTime::from_unix_timestamp(self.expires_at).map_err(|_| "invalid time")?.format(format).map_err(|_| "invalid time")?,
            "operation": self.operation(), "signature_hex": signature_hex,
        }))
    }
}

/// Highest monthly hard budget a signed app change may set, in EUR cents.
/// Core, the root broker and the apps all enforce this one constant; a
/// core.env value above it still applies until the owner lowers it.
pub const MAX_MONTHLY_BUDGET_CENTS: u64 = 50_000;

/// Monthly paid-API budget in EUR cents, as stored in `budget.json`.
/// Integers only, so every client produces the same signed bytes.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MonthlyBudget {
    pub monthly_hard_cents: u64,
    pub monthly_soft_cents: u64,
}

impl MonthlyBudget {
    /// `soft <= hard <= MAX_MONTHLY_BUDGET_CENTS`; zero is a real hard stop.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.monthly_soft_cents > self.monthly_hard_cents
            || self.monthly_hard_cents > MAX_MONTHLY_BUDGET_CENTS
        {
            return Err("invalid monthly budget");
        }
        Ok(())
    }
}

/// Approval for `budget.monthly_set`: replace the monthly hard and soft
/// budget. The per-request cap is not part of it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonthlyBudgetApproval {
    pub request_id: Uuid,
    pub nonce_hex: String,
    pub user_id: Uuid,
    pub device_id: Uuid,
    pub issued_at: i64,
    pub expires_at: i64,
    pub budget: MonthlyBudget,
    /// `budget_sha256` from `GET /v1/system/models`.
    pub expected_budget_sha256: String,
}

// Field order is part of the canonical payload.
#[derive(Serialize)]
struct BudgetOperation<'a> {
    action: &'static str,
    monthly_hard_cents: u64,
    monthly_soft_cents: u64,
    expected_budget_sha256: &'a str,
}

impl MonthlyBudgetApproval {
    fn operation(&self) -> BudgetOperation<'_> {
        BudgetOperation {
            action: "budget_monthly_set",
            monthly_hard_cents: self.budget.monthly_hard_cents,
            monthly_soft_cents: self.budget.monthly_soft_cents,
            expected_budget_sha256: &self.expected_budget_sha256,
        }
    }

    /// Canonical payload: compact serde_json of the operation.
    pub fn canonical_payload(&self) -> Result<Vec<u8>, &'static str> {
        serde_json::to_vec(&self.operation()).map_err(|_| "invalid operation")
    }

    pub fn message(&self) -> Result<Vec<u8>, &'static str> {
        self.budget.validate()?;
        let state: [u8; 32] = hex::decode(&self.expected_budget_sha256)
            .map_err(|_| "invalid budget hash")?
            .try_into()
            .map_err(|_| "invalid budget hash")?;
        let nonce = hex::decode(&self.nonce_hex).map_err(|_| "invalid nonce")?;
        approval_message(
            "budget.monthly_set",
            &Sha256::digest(self.canonical_payload()?).into(),
            self.request_id,
            &nonce,
            self.user_id,
            self.device_id,
            OffsetDateTime::from_unix_timestamp(self.issued_at).map_err(|_| "invalid time")?,
            OffsetDateTime::from_unix_timestamp(self.expires_at).map_err(|_| "invalid time")?,
            &state,
        )
    }

    /// Produce only the narrow broker request, never arbitrary signed JSON.
    pub fn signed_request(&self, signature_hex: &str) -> Result<serde_json::Value, &'static str> {
        self.message()?;
        if hex::decode(signature_hex)
            .map_err(|_| "invalid signature")?
            .len()
            != 64
        {
            return Err("invalid signature");
        }
        let format = &time::format_description::well_known::Rfc3339;
        Ok(serde_json::json!({
            "request_id": self.request_id, "nonce_hex": self.nonce_hex,
            "user_id": self.user_id, "device_id": self.device_id,
            "issued_at": OffsetDateTime::from_unix_timestamp(self.issued_at).map_err(|_| "invalid time")?.format(format).map_err(|_| "invalid time")?,
            "expires_at": OffsetDateTime::from_unix_timestamp(self.expires_at).map_err(|_| "invalid time")?.format(format).map_err(|_| "invalid time")?,
            "operation": self.operation(), "signature_hex": signature_hex,
        }))
    }
}

/// Stable v1 broker signing format. Hashes bind the operation and policy snapshot;
/// native clients must obtain fresh OS authentication before signing these bytes.
#[allow(clippy::too_many_arguments)]
pub fn approval_message(
    action: &str,
    payload_hash: &[u8; 32],
    request_id: Uuid,
    nonce: &[u8],
    user_id: Uuid,
    device_id: Uuid,
    issued_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    target_state_hash: &[u8; 32],
) -> Result<Vec<u8>, &'static str> {
    if action.is_empty()
        || action.len() > 64
        || action.chars().any(char::is_control)
        || nonce.len() != 32
        || expires_at <= issued_at
        || expires_at - issued_at > time::Duration::minutes(5)
    {
        return Err("invalid privileged approval");
    }
    let mut message = Vec::with_capacity(256);
    message.extend_from_slice(b"jarvis-privileged-config-v1\0");
    message.extend_from_slice(&(action.len() as u16).to_be_bytes());
    message.extend_from_slice(action.as_bytes());
    message.extend_from_slice(payload_hash);
    message.extend_from_slice(request_id.as_bytes());
    message.extend_from_slice(nonce);
    message.extend_from_slice(user_id.as_bytes());
    message.extend_from_slice(device_id.as_bytes());
    message.extend_from_slice(&issued_at.unix_timestamp().to_be_bytes());
    message.extend_from_slice(&expires_at.unix_timestamp().to_be_bytes());
    message.extend_from_slice(target_state_hash);
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_action_nonce_and_approval_lifetime() {
        let issued = OffsetDateTime::from_unix_timestamp(1).unwrap();
        let encode = |action: &str, nonce: &[u8], lifetime: i64| {
            approval_message(
                action,
                &[1; 32],
                Uuid::from_bytes([2; 16]),
                nonce,
                Uuid::from_bytes([3; 16]),
                Uuid::from_bytes([4; 16]),
                issued,
                issued + time::Duration::seconds(lifetime),
                &[5; 32],
            )
        };
        for action in ["", "model.set_enabled\n", "model\0set_enabled"] {
            assert!(encode(action, &[0; 32], 120).is_err());
        }
        assert!(encode(&"a".repeat(65), &[0; 32], 120).is_err());
        for length in [0, 31, 33] {
            assert!(encode("model.set_enabled", &vec![0; length], 120).is_err());
        }
        for lifetime in [-1, 0, 301] {
            assert!(encode("model.set_enabled", &[0; 32], lifetime).is_err());
        }
        assert!(encode("model.set_enabled", &[0; 32], 300).is_ok());
    }

    /// Fixed `model.routing_set` vector for the Swift and Kotlin clients.
    const ROUTING_CANONICAL_PAYLOAD: &str = r#"{"action":"model_routing_set","routing":{"version":1,"paid_api":"off","tiers":{"cheap":{"chain":[{"provider":"huggingface","model":"org/modèl"},{"provider":"claude-cli","model":"claude-haiku-4-5"}],"metered_after_subscription":false},"hard":{"chain":[{"provider":"claude-cli","model":"claude-opus-5"},{"provider":"anthropic-api","model":"claude-opus-5"}],"metered_after_subscription":true}}},"expected_routing_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#;
    const ROUTING_CANONICAL_PAYLOAD_SHA256: &str =
        "a9c73476991bb884fbaf43378882c25f4403a8ce3daa44d1012221ce15e30a59";

    #[test]
    fn fixed_routing_vector_is_compact_ordered_and_omits_absent_tiers() {
        // Built from loose JSON: key order, whitespace and a `null` tier in
        // the input must not change the signed bytes.
        let routing: RoutingDocument = serde_json::from_str(
            r#"{"tiers":{"hard":{"metered_after_subscription":true,"chain":[
                 {"model":"claude-opus-5","provider":"claude-cli"},
                 {"provider":"anthropic-api","model":"claude-opus-5"}]},
               "default":null,
               "cheap":{"chain":[{"provider":"huggingface","model":"org/modèl"},
                                 {"provider":"claude-cli","model":"claude-haiku-4-5"}]}},
              "paid_api":"off","version":1}"#,
        )
        .unwrap();
        let approval = ModelRoutingApproval {
            request_id: Uuid::from_bytes([1; 16]),
            nonce_hex: "02".repeat(32),
            user_id: Uuid::from_bytes([3; 16]),
            device_id: Uuid::from_bytes([4; 16]),
            issued_at: 1,
            expires_at: 121,
            routing,
            expected_routing_sha256:
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        };
        let payload = approval.canonical_payload().unwrap();
        assert_eq!(
            String::from_utf8(payload.clone()).unwrap(),
            ROUTING_CANONICAL_PAYLOAD
        );
        assert_eq!(
            hex::encode(Sha256::digest(&payload)),
            ROUTING_CANONICAL_PAYLOAD_SHA256
        );
        let message = approval.message().unwrap();
        let action = b"model.routing_set";
        assert_eq!(&message[30..30 + action.len()], action);
        assert_eq!(
            hex::encode(&message[30 + action.len()..30 + action.len() + 32]),
            ROUTING_CANONICAL_PAYLOAD_SHA256
        );
        let mut changed = approval.clone();
        changed.expected_routing_sha256 = "00".repeat(32);
        assert_ne!(changed.message().unwrap(), message);
        changed = approval.clone();
        changed.routing.paid_api = PaidApi::Allowed;
        assert_ne!(changed.message().unwrap(), message);
        changed = approval.clone();
        changed.routing.research_web_search = ResearchWebSearch::On;
        assert!(String::from_utf8(changed.canonical_payload().unwrap())
            .unwrap()
            .ends_with(r#"}},"research_web_search":"on"},"expected_routing_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#));
        assert_ne!(changed.message().unwrap(), message);
        let on = changed.message().unwrap();
        changed.routing.research_web_search = ResearchWebSearch::Auto;
        assert!(String::from_utf8(changed.canonical_payload().unwrap())
            .unwrap()
            .ends_with(r#"}},"research_web_search":"auto"},"expected_routing_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#));
        assert_ne!(changed.message().unwrap(), on);
        changed.routing.research_web_search = ResearchWebSearch::Off;
        assert_eq!(changed.message().unwrap(), message);
        changed = approval;
        changed.routing.version = 2;
        assert!(changed.message().is_err());
        assert!(serde_json::from_str::<RoutingDocument>(r#"{"version":1,"extra":1}"#).is_err());
    }

    /// Fixed `budget.monthly_set` vector for the Swift, Kotlin and desktop clients.
    const BUDGET_CANONICAL_PAYLOAD: &str = r#"{"action":"budget_monthly_set","monthly_hard_cents":12000,"monthly_soft_cents":10000,"expected_budget_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#;
    const BUDGET_CANONICAL_PAYLOAD_SHA256: &str =
        "414ab78a2b9811eda7d2c203d758c3c03957e607d8c0ae7e41e9c9b7330e7c5a";

    fn budget_approval() -> MonthlyBudgetApproval {
        MonthlyBudgetApproval {
            request_id: Uuid::from_bytes([1; 16]),
            nonce_hex: "02".repeat(32),
            user_id: Uuid::from_bytes([3; 16]),
            device_id: Uuid::from_bytes([4; 16]),
            issued_at: 1,
            expires_at: 121,
            budget: MonthlyBudget {
                monthly_hard_cents: 12_000,
                monthly_soft_cents: 10_000,
            },
            expected_budget_sha256:
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        }
    }

    #[test]
    fn fixed_budget_vector_binds_action_amounts_and_state() {
        let approval = budget_approval();
        let payload = approval.canonical_payload().unwrap();
        assert_eq!(
            String::from_utf8(payload.clone()).unwrap(),
            BUDGET_CANONICAL_PAYLOAD
        );
        assert_eq!(
            hex::encode(Sha256::digest(&payload)),
            BUDGET_CANONICAL_PAYLOAD_SHA256
        );
        let message = approval.message().unwrap();
        let action = b"budget.monthly_set";
        assert_eq!(&message[30..30 + action.len()], action);
        assert_eq!(
            hex::encode(&message[30 + action.len()..30 + action.len() + 32]),
            BUDGET_CANONICAL_PAYLOAD_SHA256
        );
        let mut changed = approval.clone();
        changed.budget.monthly_hard_cents += 1;
        assert_ne!(changed.message().unwrap(), message);
        changed = approval.clone();
        changed.budget.monthly_soft_cents -= 1;
        assert_ne!(changed.message().unwrap(), message);
        changed = approval.clone();
        changed.expected_budget_sha256 = "00".repeat(32);
        assert_ne!(changed.message().unwrap(), message);
        changed = approval;
        changed.expected_budget_sha256 = "00".repeat(31);
        assert!(changed.message().is_err());
    }

    #[test]
    fn monthly_budget_is_bounded_and_soft_never_exceeds_hard() {
        let budget = |hard, soft| MonthlyBudget {
            monthly_hard_cents: hard,
            monthly_soft_cents: soft,
        };
        for valid in [
            budget(0, 0),
            budget(MAX_MONTHLY_BUDGET_CENTS, MAX_MONTHLY_BUDGET_CENTS),
            budget(12_000, 0),
        ] {
            assert!(valid.validate().is_ok(), "{valid:?}");
        }
        for invalid in [
            budget(100, 101),
            budget(MAX_MONTHLY_BUDGET_CENTS + 1, 0),
            budget(u64::MAX, u64::MAX),
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
            let mut approval = budget_approval();
            approval.budget = invalid;
            assert!(approval.message().is_err());
        }
        for raw in [
            r#"{"monthly_hard_cents":12.5,"monthly_soft_cents":0}"#,
            r#"{"monthly_hard_cents":-1,"monthly_soft_cents":0}"#,
            r#"{"monthly_hard_cents":1e3,"monthly_soft_cents":0}"#,
            r#"{"monthly_hard_cents":100}"#,
            r#"{"monthly_hard_cents":100,"monthly_soft_cents":0,"per_request":1}"#,
        ] {
            assert!(serde_json::from_str::<MonthlyBudget>(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn research_web_search_parses_auto_and_orders_loosening() {
        use ResearchWebSearch::{Auto, Off, On};
        let parse = |raw: &str| serde_json::from_str::<RoutingDocument>(raw);
        assert_eq!(
            parse(r#"{"version":1,"research_web_search":"auto"}"#)
                .unwrap()
                .research_web_search,
            Auto
        );
        assert!(parse(r#"{"version":1,"research_web_search":"AUTO"}"#).is_err());
        // Loosening: off -> on, off -> auto, on -> auto. The reverse tightens.
        assert!(On > Off && Auto > Off && Auto > On);
        assert!(Off < On && On < Auto);
    }

    #[test]
    fn fixed_v1_vector_preserves_field_order_and_big_endian_timestamps() {
        let result = approval_message(
            "model.set_enabled",
            &[0x11; 32],
            Uuid::from_bytes([0x22; 16]),
            &[0x33; 32],
            Uuid::from_bytes([0x44; 16]),
            Uuid::from_bytes([0x55; 16]),
            OffsetDateTime::from_unix_timestamp(1).unwrap(),
            OffsetDateTime::from_unix_timestamp(2).unwrap(),
            &[0x66; 32],
        )
        .unwrap();
        let expected = format!(
            "{}0011{}{}{}{}{}{}00000000000000010000000000000002{}",
            hex::encode(b"jarvis-privileged-config-v1\0"),
            hex::encode(b"model.set_enabled"),
            "11".repeat(32),
            "22".repeat(16),
            "33".repeat(32),
            "44".repeat(16),
            "55".repeat(16),
            "66".repeat(32),
        );
        assert_eq!(hex::encode(result), expected);
    }
}
