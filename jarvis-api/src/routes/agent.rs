//! Agentic execution — Jarvis' hands (ADR-029). Read-only actions run autonomously
//! behind the kill switch + a configured sandbox; mutating actions are held as a
//! pending record and only run once the owner signs their nonce with a trusted,
//! biometric-gated device. Every attempt — ok, denied, pending, error — is written
//! to the append-only agent audit log. The LLM can propose; only a signed human
//! can commit.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use jarvis_store::serde_bridge::{BindExt, TakeExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use jarvis_agent as agent;
use jarvis_identity as identity;

use crate::audit::record_agent_audit;
use crate::error::{bad_request, unauthorized};
use crate::validation;
use crate::{AppState, Authed};

use super::auth::ApproveReq;

#[derive(Serialize)]
struct PendingCreate {
    id: String,
    user_id: String,
    requesting_device_id: String,
    action_type: String,
    action: String,
    preview: String,
    #[serde(with = "serde_bytes")]
    nonce: Vec<u8>,
}

#[derive(Deserialize)]
struct PendingListRow {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    action_type: String,
    action: String,
    preview: String,
    #[serde(with = "serde_bytes")]
    nonce: Vec<u8>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

#[derive(Deserialize)]
struct PendingApprovalRow {
    #[serde(with = "serde_bytes")]
    nonce: Vec<u8>,
    action: String,
    action_type: String,
}

#[derive(Deserialize)]
struct Claimed {
    id: String,
}

/// Bytes the approving device must sign: domain-separated and bound to this
/// pending action, its nonce, the SHA-256 of the stored action JSON and the
/// approving device, so a login/unlock nonce signature or one for another
/// action never verifies here.
fn approval_message(
    pending_id: Uuid,
    nonce: &[u8],
    action_json: &str,
    device_id: Uuid,
) -> Option<Vec<u8>> {
    let action_sha256 = Sha256::digest(action_json.as_bytes());
    jarvis_client_core::agent_approval_message(pending_id, nonce, &action_sha256, device_id).ok()
}

/// Pending actions one user may have waiting. Bounds the pending list (each
/// entry can carry up to 16 KiB of `action_json` plus its preview) so approver
/// clients can always read it.
const MAX_PENDING_AGENT_ACTIONS: u64 = 16;

/// Whether a device on `platform` may approve `action`. A phone approves only
/// the kinds it can show in full and only actions small enough to be listed in
/// full. macOS keeps its earlier rule (every kind) until the desktop app shows
/// and re-hashes `action_json` too. Any other platform or kind is refused.
fn approvable_on(platform: &str, action: &agent::Action, action_json: &str) -> bool {
    match platform {
        "macos" => true,
        "ios" | "android" => {
            jarvis_client_core::MOBILE_APPROVABLE_AGENT_ACTIONS
                .contains(&agent::action_type(action))
                && action_json.len() <= jarvis_client_core::MAX_REVIEWABLE_ACTION_JSON_LEN
        }
        _ => false,
    }
}

/// Run a single read-only agent action (ADR-029 phase 4a). Gated by the kill
/// switch + a configured sandbox; only `Auto` (read-only) actions run; every
/// attempt — ok, denied, or error — is written to the append-only audit log.
pub(crate) async fn agent_action(
    authed: Authed,
    State(state): State<AppState>,
    Json(action): Json<agent::Action>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.agent_enabled {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "agent disabled", "hint": "zet JARVIS_AGENT_ENABLED=true" })),
        ));
    }
    let Some(sandbox) = state.agent_sandbox.clone() else {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "no workspace", "hint": "zet JARVIS_AGENT_WORKSPACE_ROOT" })),
        ));
    };
    let at = agent::action_type(&action).to_string();
    let risk = agent::classify(&action);
    // Prompts and write content can contain sensitive material. The audit trail
    // records the capability, risk and outcome, never unredacted action payloads.
    let detail = None;

    // Mutating actions (4b) need a device-signed approval: validate + preview,
    // store a pending action, and return its nonce for the owner to sign.
    if agent::is_mutating(&action) {
        let preview = match agent::preview(&sandbox, &action).await {
            Ok(p) => p,
            Err(_e) => {
                // A protected/escaping target is refused now — no pending created.
                record_agent_audit(
                    &state,
                    authed.device.id,
                    &at,
                    detail,
                    risk,
                    "denied",
                    Some("action refused"),
                )
                .await;
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "agent action refused" })),
                ));
            }
        };
        // ponytail: count-then-create, so concurrent proposals can pass the cap
        // by a few (the list stays capped); a transaction if that ever matters.
        let refusal = match pending_count(&state, authed.user.id).await {
            Some(count) if count < MAX_PENDING_AGENT_ACTIONS => None,
            Some(_) => Some((
                "denied",
                "pending cap",
                StatusCode::TOO_MANY_REQUESTS,
                "too many agent actions are waiting for approval",
            )),
            None => Some((
                "error",
                "pending count failed",
                StatusCode::SERVICE_UNAVAILABLE,
                "could not check pending actions",
            )),
        };
        if let Some((outcome, note, status, error)) = refusal {
            record_agent_audit(
                &state,
                authed.device.id,
                &at,
                detail,
                risk,
                outcome,
                Some(note),
            )
            .await;
            return Err((status, Json(json!({ "error": error }))));
        }
        let mut nonce = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);
        let id = Uuid::now_v7();
        let action_json = serde_json::to_string(&action).unwrap_or_default();
        let res = state
            .db
            .query(
                "CREATE agent_pending_actions SET id = $id, user_id = $user_id, \
             requesting_device_id = $requesting_device_id, action_type = $action_type, \
             action = $action, preview = $preview, nonce = <bytes>$nonce, status = 'pending', \
             created_at = time::now(), expires_at = time::now() + 5m, resolved_at = NONE, \
             approved_by_device_id = NONE RETURN NONE",
            )
            .bind_vars(PendingCreate {
                id: id.to_string(),
                user_id: authed.user.id.to_string(),
                requesting_device_id: authed.device.id.to_string(),
                action_type: at.clone(),
                action: action_json,
                preview: preview.clone(),
                nonce: nonce.to_vec(),
            })
            .await
            .and_then(|response| response.check());
        if let Err(error) = res {
            // Only the kind: the message can quote the refused action.
            tracing::warn!(kind = error.kind_str(), "failed to create pending action");
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "internal error" })),
            ));
        }
        record_agent_audit(&state, authed.device.id, &at, detail, risk, "pending", None).await;
        return Ok(Json(json!({
            "needs_approval": true,
            "pending_id": id,
            "nonce": hex::encode(nonce),
            "action": at,
            "preview": preview,
        })));
    }

    match agent::execute(&sandbox, &action).await {
        Ok(outcome) => {
            let note = outcome.truncated.then_some("output truncated");
            record_agent_audit(&state, authed.device.id, &at, detail, risk, "ok", note).await;
            Ok(Json(json!({
                "action": at,
                "output": outcome.output,
                "truncated": outcome.truncated,
            })))
        }
        Err(e) => {
            let denied = matches!(
                e,
                agent::AgentError::Denied(_) | agent::AgentError::OutsideSandbox
            );
            let (label, code) = if denied {
                ("denied", StatusCode::FORBIDDEN)
            } else {
                ("error", StatusCode::BAD_REQUEST)
            };
            record_agent_audit(
                &state,
                authed.device.id,
                &at,
                detail,
                risk,
                label,
                Some("action failed"),
            )
            .await;
            Err((code, Json(json!({ "error": "agent action failed" }))))
        }
    }
}

/// Live pending actions of `user_id`; `None` when the count failed.
async fn pending_count(state: &AppState, user_id: Uuid) -> Option<u64> {
    let rows: Result<Vec<Value>, surrealdb::Error> = async {
        state
            .db
            .query(
                "SELECT count() AS n FROM agent_pending_actions WHERE user_id = $user_id \
                 AND status = 'pending' AND expires_at > time::now() GROUP ALL",
            )
            .bind_vars(json!({"user_id": user_id.to_string()}))
            .await?
            .take_serde(0)
    }
    .await;
    match rows {
        Ok(rows) => Some(rows.first().and_then(|row| row["n"].as_u64()).unwrap_or(0)),
        Err(error) => {
            tracing::warn!(%error, "failed to count pending actions");
            None
        }
    }
}

/// Mutating actions awaiting the owner's device-signed approval (ADR-029 4b).
pub(crate) async fn agent_pending(authed: Authed, State(state): State<AppState>) -> Json<Value> {
    let rows: Vec<PendingListRow> = match state
        .db
        .query(format!(
            "SELECT record::id(id) AS id, action_type, action, preview, nonce, created_at \
         FROM agent_pending_actions WHERE user_id = $user_id AND status = 'pending' \
         AND expires_at > time::now() ORDER BY created_at DESC \
         LIMIT {MAX_PENDING_AGENT_ACTIONS}"
        ))
        .bind_vars(json!({"user_id": authed.user.id.to_string()}))
        .await
    {
        Ok(mut response) => response.take_serde(0).unwrap_or_default(),
        Err(error) => {
            tracing::warn!(%error, "failed to list pending actions");
            Vec::new()
        }
    };
    let approver = identity::surreal::APPROVER_PLATFORMS.contains(&authed.device.platform.as_str());
    let entries: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            // The exact bytes `action_sha256` hashes, so an approver can show and
            // re-hash them; omitted (null) when too large to review on a phone,
            // and for devices that cannot approve.
            let action_json = (approver
                && row.action.len() <= jarvis_client_core::MAX_REVIEWABLE_ACTION_JSON_LEN)
                .then_some(row.action.as_str());
            json!({ "pending_id": row.id, "action": row.action_type, "preview": row.preview,
                "nonce": hex::encode(row.nonce),
                "action_sha256": hex::encode(Sha256::digest(row.action.as_bytes())),
                "action_json": action_json,
                "approval_message": jarvis_client_core::AGENT_APPROVAL_MESSAGE_V1,
                "created_at": row.created_at.format(&time::format_description::well_known::Rfc3339).unwrap_or_default() })
        })
        .collect();
    Json(json!({ "pending": entries }))
}

/// Approve a pending mutation by signing its `agent-approval-v1` message with a
/// trusted device, then execute it once (ADR-029 4b). Raw-nonce signatures (the
/// pre-v1 format, and what login/unlock sign) are refused. The signature proves
/// owner presence (the approving device asks for biometrics; on mobile the key
/// itself is biometric-bound); the stored action is what
/// runs — the LLM can propose, only a signed human can commit.
pub(crate) async fn agent_pending_approve(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(req): Json<ApproveReq>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if !state.agent_enabled {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "agent disabled", "hint": "zet JARVIS_AGENT_ENABLED=true" })),
        ));
    }
    if !validation::is_hex_of_len(&req.signature, validation::ED25519_SIGNATURE_HEX_LEN) {
        return Err(bad_request("invalid signature"));
    }
    let signature =
        hex::decode(&req.signature).map_err(|_| bad_request("invalid signature encoding"))?;
    let Some(sandbox) = state.agent_sandbox.clone() else {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "no workspace" })),
        ));
    };

    // Fetch the pending action (must be this user's, still pending + unexpired).
    let row: Option<PendingApprovalRow> = state.db.query(
        "SELECT nonce, action, action_type FROM agent_pending_actions WHERE record::id(id) = $id \
         AND user_id = $user_id AND status = 'pending' AND expires_at > time::now() LIMIT 1",
    ).bind_vars(json!({"id": id.to_string(), "user_id": authed.user.id.to_string()})).await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":"internal error"}))))?
        .take_serde(0).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":"internal error"}))))?;
    let PendingApprovalRow {
        nonce,
        action: action_json,
        action_type: at,
    } = row.ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such pending action" })),
        )
    })?;

    let action: agent::Action = serde_json::from_str(&action_json).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "corrupt pending action" })),
        )
    })?;
    if !approvable_on(&authed.device.platform, &action, &action_json) {
        record_agent_audit(
            &state,
            authed.device.id,
            &at,
            None,
            agent::RiskClass::NeedsApproval,
            "denied",
            Some("not approvable on this platform"),
        )
        .await;
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "this action cannot be approved on this device" })),
        ));
    }

    // Verify the owner's device signature over the action-bound v1 message.
    let message =
        approval_message(id, &nonce, &action_json, authed.device.id).ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "corrupt pending action" })),
            )
        })?;
    identity::verify_device_signature(
        &state.db,
        authed.user.id,
        authed.device.id,
        &message,
        &signature,
    )
    .await
    .map_err(|_| unauthorized())?;

    // Consume it atomically — mark executed so it can never run twice (replay).
    let mut claimed_response = state.db.query(
        "UPDATE agent_pending_actions SET status = 'executed', approved_by_device_id = $device_id, \
         resolved_at = time::now() WHERE record::id(id) = $id AND user_id = $user_id \
         AND status = 'pending' AND expires_at > time::now() RETURN record::id(id) AS id",
    ).bind_vars(json!({"id": id.to_string(), "user_id": authed.user.id.to_string(), "device_id": authed.device.id.to_string()})).await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":"internal error"}))))?;
    let claimed: Option<Claimed> = claimed_response.take_serde(0).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"internal error"})),
        )
    })?;
    if claimed.map(|row| row.id) != Some(id.to_string()) {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({ "error": "already resolved" })),
        ));
    }

    match agent::execute(&sandbox, &action).await {
        Ok(outcome) => {
            let note = outcome.truncated.then_some("output truncated");
            record_agent_audit(
                &state,
                authed.device.id,
                &at,
                None,
                agent::RiskClass::NeedsApproval,
                "ok",
                note,
            )
            .await;
            Ok(Json(
                json!({ "action": at, "output": outcome.output, "truncated": outcome.truncated }),
            ))
        }
        Err(_e) => {
            record_agent_audit(
                &state,
                authed.device.id,
                &at,
                None,
                agent::RiskClass::NeedsApproval,
                "error",
                Some("action failed"),
            )
            .await;
            Err((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "agent action failed" })),
            ))
        }
    }
}

/// Deny a pending mutation (no signature needed — the denier is authenticated and
/// a denial only cancels).
pub(crate) async fn agent_pending_deny(
    authed: Authed,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let mut response = state
        .db
        .query(
            "UPDATE agent_pending_actions SET status = 'denied', resolved_at = time::now() \
         WHERE record::id(id) = $id AND user_id = $user_id AND status = 'pending' \
         AND expires_at > time::now() RETURN record::id(id) AS id",
        )
        .bind_vars(json!({"id": id.to_string(), "user_id": authed.user.id.to_string()}))
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error":"internal error"})),
            )
        })?;
    let denied: Option<Claimed> = response.take_serde(0).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"internal error"})),
        )
    })?;
    if denied.map(|row| row.id) != Some(id.to_string()) {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such pending action" })),
        ));
    }
    record_agent_audit(
        &state,
        authed.device.id,
        "pending",
        None,
        agent::RiskClass::NeedsApproval,
        "denied",
        Some("denied by owner"),
    )
    .await;
    Ok(Json(json!({ "status": "denied" })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn approval_signature_is_domain_separated_and_action_bound() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let public_key = key.verifying_key().to_bytes();
        let verify = |message: &[u8], signature: &[u8]| {
            identity::verify_signature(&public_key, message, signature).is_ok()
        };
        let (id, device) = (Uuid::now_v7(), Uuid::now_v7());
        let nonce = [1_u8; 32];
        let action = r#"{"type":"write_file","path":"note.txt","content":"ok"}"#;
        let message = approval_message(id, &nonce, action, device).unwrap();
        let signature = key.sign(&message).to_bytes();
        assert!(verify(&message, &signature));

        // A login/unlock (raw nonce) signature never approves.
        assert!(!verify(&message, &key.sign(&nonce).to_bytes()));
        // A signature for action A never approves action B or a tampered A.
        for other in [
            approval_message(Uuid::now_v7(), &nonce, action, device),
            approval_message(id, &[2; 32], action, device),
            approval_message(id, &nonce, r#"{"type":"git_commit","message":"x"}"#, device),
            approval_message(id, &nonce, &action.replace("ok", "no"), device),
            approval_message(id, &nonce, action, Uuid::now_v7()),
        ] {
            assert!(!verify(&other.unwrap(), &signature));
        }
        assert!(approval_message(id, &nonce[..31], action, device).is_none());
    }

    #[test]
    fn phones_approve_only_listed_kinds_they_can_show_in_full() {
        let write = |content: String| agent::Action::WriteFile {
            path: "note.txt".into(),
            content,
        };
        let json = |action: &agent::Action| serde_json::to_string(action).unwrap();
        let small = write("ok".into());
        let commit = agent::Action::GitCommit {
            message: "x".into(),
        };
        let code = agent::Action::ClaudeCode { prompt: "x".into() };
        // Exactly at the limit, and one byte over.
        let overhead = json(&write(String::new())).len();
        let limit =
            write("x".repeat(jarvis_client_core::MAX_REVIEWABLE_ACTION_JSON_LEN - overhead));
        assert_eq!(
            json(&limit).len(),
            jarvis_client_core::MAX_REVIEWABLE_ACTION_JSON_LEN
        );
        let large =
            write("x".repeat(jarvis_client_core::MAX_REVIEWABLE_ACTION_JSON_LEN + 1 - overhead));
        for phone in ["ios", "android"] {
            assert!(approvable_on(phone, &small, &json(&small)));
            assert!(approvable_on(phone, &limit, &json(&limit)));
            assert!(!approvable_on(phone, &commit, &json(&commit)));
            assert!(!approvable_on(phone, &code, &json(&code)));
            assert!(!approvable_on(phone, &large, &json(&large)));
        }
        for action in [&small, &commit, &code, &large] {
            assert!(approvable_on("macos", action, &json(action)));
            for other in ["linux", "windows", "", "iOS"] {
                assert!(!approvable_on(other, action, &json(action)));
            }
        }
    }

    /// serde_json's escaping, which the phone apps re-create to hash what they
    /// show: `"`, `\\`, \b \f \n \r \t, other controls as lowercase `\u00xx`;
    /// DEL, `/`, U+2028 and non-ASCII stay raw UTF-8.
    #[test]
    fn stored_action_json_escaping_matches_the_mobile_vector() {
        let action = agent::Action::WriteFile {
            path: "a/\"b\".txt".into(),
            content: "\\\u{8}\u{c}\n\r\t\u{1}\u{1f}\u{7f}é\u{2028}😀".into(),
        };
        let json = serde_json::to_string(&action).unwrap();
        assert_eq!(
            json,
            "{\"type\":\"write_file\",\"path\":\"a/\\\"b\\\".txt\",\"content\":\"\\\\\\b\\f\\n\\r\\t\\u0001\\u001f\u{7f}é\u{2028}😀\"}"
        );
        assert_eq!(
            hex::encode(Sha256::digest(json.as_bytes())),
            "e151c338cf311d5531b50c2451032bb04fe5bb8e6bfb5e6ab6535a1080f51aa5"
        );
        let commit = agent::Action::GitCommit {
            message: "Fix \"x\"\n\nBody".into(),
        };
        assert_eq!(
            serde_json::to_string(&commit).unwrap(),
            r#"{"type":"git_commit","message":"Fix \"x\"\n\nBody"}"#
        );
    }

    #[test]
    fn stored_action_json_matches_the_client_core_vector() {
        let action = agent::Action::WriteFile {
            path: "note.txt".into(),
            content: "ok".into(),
        };
        let json = serde_json::to_string(&action).unwrap();
        assert_eq!(
            json,
            r#"{"type":"write_file","path":"note.txt","content":"ok"}"#
        );
        assert_eq!(
            hex::encode(Sha256::digest(json.as_bytes())),
            "8d2dd02e0f1e485d0be7f748f2fdd0d2160dd245b000ca1bff1ca15cd043dbe5"
        );
    }
}
