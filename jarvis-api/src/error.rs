//! Shared HTTP error/response helpers. Every error the API returns to a client
//! is deliberately opaque — a fixed shape (`{"error": ...}`) and a status code,
//! with the real cause going to logs/traces only. This keeps internal details
//! (DB errors, identity internals) from leaking across the trust boundary.

use axum::{http::StatusCode, Json};
use serde_json::{json, Value};
use std::future::Future;

use jarvis_identity as identity;
use jarvis_portfolio as portfolio;
use jarvis_speech as speech;

/// A refused request: the status and a JSON body with an `error` text.
pub(crate) type ApiError = (StatusCode, Json<Value>);
/// What a handler returns. A plain JSON body, unless `T` says otherwise,
/// answers 200.
pub(crate) type ApiResult<T = Json<Value>> = Result<T, ApiError>;

pub(crate) fn unauthorized() -> (StatusCode, Json<Value>) {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized" })),
    )
}

pub(crate) fn internal(e: identity::IdentityError) -> (StatusCode, Json<Value>) {
    // Errors are deliberately opaque to clients; the cause goes to the log.
    // IdentityError carries no secrets or user data (ASVS 16.3.4).
    tracing::warn!(error = %e, "internal identity error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "internal error" })),
    )
}

/// Finish `work`, with its audit line, also when the caller is gone.
pub(crate) async fn finish<T: Send + 'static>(
    work: impl Future<Output = Result<T, (StatusCode, Json<Value>)>> + Send + 'static,
) -> Result<T, (StatusCode, Json<Value>)> {
    tokio::spawn(work).await.unwrap_or_else(|_| {
        Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "the request failed; it is unknown what was done" })),
        ))
    })
}

pub(crate) fn bad_request(message: &str) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message })))
}

pub(crate) fn portfolio_err(_e: portfolio::PortfolioError) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "internal error" })),
    )
}

/// `message` goes to the client as it is, so it may hold no internal detail.
pub(crate) fn api_error(status: StatusCode, message: &str) -> ApiError {
    (status, Json(json!({ "error": message })))
}

pub(crate) fn not_found(message: &str) -> ApiError {
    api_error(StatusCode::NOT_FOUND, message)
}

/// Log the cause first: the client learns only that something failed.
pub(crate) fn internal_error() -> ApiError {
    api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

pub(crate) fn speech_err(e: speech::SpeechError) -> (StatusCode, Json<Value>) {
    match e {
        speech::SpeechError::TooShort => bad_request("audio was empty or too short"),
        speech::SpeechError::NotConfigured(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "speech engine not configured" })),
        ),
        speech::SpeechError::Failed(_) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": "speech engine failed" })),
        ),
    }
}
