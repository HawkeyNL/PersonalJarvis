//! Passwords augment device signatures; they never create trusted devices or
//! authorize management operations on their own.
use crate::{
    audit::record_security_event,
    error::{bad_request, finish, internal, unauthorized},
    notify::{CopierAlert, Notifier, NotifyEvent},
    rate_limit::{
        device_password_key, note_password_failure, note_password_verified, password_backoff,
        DEVICE_PASSWORD_BACKOFF,
    },
    AppState, Authed,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use jarvis_client_core::account::AccountAction;
use jarvis_identity::{
    password::{AccountPassword, PasswordError, PasswordService},
    surreal::account,
    IdentityError,
};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PasswordChange {
    password: AccountPassword,
    current_password: Option<AccountPassword>,
}

/// Forgotten-password recovery carries no current password: the device
/// signature and local root confirmation on the Home Node replace it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PasswordReset {
    password: AccountPassword,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Approval {
    signature: String,
}

pub(crate) async fn status(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let owner = jarvis_identity::first_user(&state.db)
        .await
        .map_err(internal)?;
    let required = match owner {
        Some(owner) => account::password_required(&state.db, owner.id)
            .await
            .map_err(internal)?,
        None => false,
    };
    Ok(Json(json!({"protocol":1, "password_required":required,
        "bootstrap_required":account::bootstrap_available(&state.db).await.map_err(internal)?})))
}

pub(crate) async fn password_request(
    auth: Authed,
    State(state): State<AppState>,
    Json(req): Json<PasswordChange>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if state
        .rate_limiter
        .password_backoff(
            &device_password_key(auth.device.id),
            DEVICE_PASSWORD_BACKOFF,
        )
        .is_some()
    {
        return Err(password_backoff());
    }
    match account::verify_password(
        &state.db,
        PasswordService::shared(),
        auth.user.id,
        req.current_password,
    )
    .await
    {
        Ok(_) => note_password_verified(&state, Some(auth.device.id)),
        Err(jarvis_identity::IdentityError::PasswordRejected) => {
            note_password_failure(&state, Some(auth.device.id));
            record_security_event(
                &state,
                Some(auth.device.id),
                "account.password_change",
                "password_failed",
                None,
            )
            .await;
            return Err(unauthorized());
        }
        Err(_) => return Err(unauthorized()),
    }
    let stored =
        PasswordService::shared()
            .hash(req.password)
            .await
            .map_err(|error| match error {
                PasswordError::Common => bad_request("password is too common; choose another"),
                _ => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error":"password service unavailable"})),
                ),
            })?;
    let request = account::request_action(
        &state.db,
        auth.user.id,
        auth.device.id,
        AccountAction::PasswordSet,
        auth.user.id,
        Some(stored),
    )
    .await
    .map_err(internal)?;
    Ok(Json(json!(request)))
}

pub(crate) async fn password_reset_request(
    auth: Authed,
    State(state): State<AppState>,
    Json(req): Json<PasswordReset>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let unavailable = || {
        (
            StatusCode::TOO_MANY_REQUESTS,
            Json(
                json!({"error":"account recovery unavailable; one is pending or the limit is reached"}),
            ),
        )
    };
    // Only a device that can sign the approval may start a recovery (checked
    // again when the request is stored and when it is signed).
    if !jarvis_identity::surreal::APPROVER_PLATFORMS.contains(&auth.device.platform.as_str()) {
        return Err(unauthorized());
    }
    // Bounds database writes (`recovery_available` expires stale recoveries)
    // and password hashing by unsigned requests from this device; the
    // database enforces the per-day limit on signed recoveries.
    if !state.rate_limiter.check(
        &format!("account-recovery:{}", auth.device.id),
        10,
        std::time::Duration::from_secs(24 * 60 * 60),
    ) {
        return Err(unavailable());
    }
    account::recovery_available(&state.db, auth.user.id)
        .await
        .map_err(|_| unavailable())?;
    let stored =
        PasswordService::shared()
            .hash(req.password)
            .await
            .map_err(|error| match error {
                PasswordError::Common => bad_request("password is too common; choose another"),
                _ => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error":"password service unavailable"})),
                ),
            })?;
    // Refused for a device that cannot sign approvals.
    let request = account::request_action(
        &state.db,
        auth.user.id,
        auth.device.id,
        AccountAction::PasswordReset,
        auth.user.id,
        Some(stored),
    )
    .await
    .map_err(|_| unauthorized())?;
    record_security_event(
        &state,
        Some(auth.device.id),
        "account.recovery.request",
        "prepared",
        None,
    )
    .await;
    Ok(Json(json!(request)))
}

pub(crate) async fn revoke_request(
    auth: Authed,
    State(state): State<AppState>,
    Path(target): Path<Uuid>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let request = account::request_action(
        &state.db,
        auth.user.id,
        auth.device.id,
        AccountAction::DeviceRevoke,
        target,
        None,
    )
    .await
    .map_err(|error| match error {
        IdentityError::LastApprover => last_approver(),
        _ => unauthorized(),
    })?;
    Ok(Json(json!(request)))
}

/// Not opaque on purpose: the owner's client must explain that another
/// approver device has to be paired first (or local root used on the node).
fn last_approver() -> (StatusCode, Json<Value>) {
    (
        StatusCode::CONFLICT,
        Json(
            json!({"error":"cannot revoke the last approver device; pair another iOS, Android or macOS device first"}),
        ),
    )
}

/// The device is revoked, but it is not sure that no entry is on its way any
/// more. An app that does not show the warning gets the notification.
pub(crate) fn revoked_unsettled(notifier: &Notifier, owner: Uuid, answer: &mut Value) {
    answer["warning"] = "the device is revoked, but one copied trade that was being sent may \
        still open. Check the copier, or halt it"
        .into();
    notifier.notify_user(NotifyEvent::Copier(CopierAlert::RevokedUnsettled), owner);
}

pub(crate) async fn approve(
    auth: Authed,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(req): Json<Approval>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // With the copier it can wait longer than an app does, and then it has to
    // go on.
    if state.copier.is_some() {
        finish(approve_to_the_end(auth, state, id, req)).await
    } else {
        approve_to_the_end(auth, state, id, req).await
    }
}

async fn approve_to_the_end(
    auth: Authed,
    state: AppState,
    id: Uuid,
    req: Approval,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if req.signature.len() != 128 {
        return Err(unauthorized());
    }
    let signature = hex::decode(req.signature).map_err(|_| unauthorized())?;
    let action = account::approve_action(&state.db, id, auth.user.id, auth.device.id, &signature);
    // It may revoke the device that approved a copier config.
    let (approved, settled) = match &state.copier {
        Some(copier) => copier.gate.revoking(action).await,
        None => (action.await, true),
    };
    let approved = match approved {
        Ok(approved) => approved,
        Err(error) => {
            let last = matches!(error, IdentityError::LastApprover);
            record_security_event(
                &state,
                Some(auth.device.id),
                "account.approve",
                if last { "last_approver" } else { "fail" },
                None,
            )
            .await;
            return Err(if last {
                last_approver()
            } else {
                unauthorized()
            });
        }
    };
    if approved.action == AccountAction::PasswordReset {
        record_security_event(
            &state,
            Some(auth.device.id),
            "account.recovery.request",
            "signed",
            None,
        )
        .await;
        return Ok(Json(json!({"status":"pending_confirmation",
            "request_id":approved.request_id,
            "expires_in_seconds":account::RECOVERY_TTL_MINUTES * 60})));
    }
    state.realtime.disconnect_owner(
        auth.user.id,
        (approved.action == AccountAction::DeviceRevoke).then_some(approved.target),
    );
    record_security_event(
        &state,
        Some(auth.device.id),
        approved.action.as_str(),
        "ok",
        None,
    )
    .await;
    let mut answer = json!({"status":"completed"});
    if approved.action == AccountAction::DeviceRevoke && !settled {
        revoked_unsettled(&state.notifier, auth.user.id, &mut answer);
    }
    Ok(Json(answer))
}
