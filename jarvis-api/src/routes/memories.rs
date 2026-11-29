//! The owner's memory facts for the app's Memory page (schema 0025): list,
//! edit and delete. Owner session like every `/v1` route; the owner sees
//! every fact in full, also the strict ones that never leave the Home Node.
//! The routes answer 503 while `JARVIS_MEMORY_ENABLED` is off. Error texts
//! are fixed and never carry the fact; logs and audit rows name ids only.

use std::time::Duration;

use axum::{
    extract::{
        rejection::{JsonRejection, PathRejection, QueryRejection},
        Path, Query, State,
    },
    http::StatusCode,
    Json,
};
use jarvis_client_core::realtime::Event;
use serde::Deserialize;
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::meme::{decode_cursor, encode_cursor};
use crate::memory::{self, Fact, MemoryError};
use crate::{AppState, Authed};

/// Request bodies of the memory routes.
pub(crate) const BODY_LIMIT: usize = 4 * 1024;
pub(crate) const DB_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 100;

type Failure = (StatusCode, Json<Value>);
type ApiResult = Result<Json<Value>, Failure>;

fn error(status: StatusCode, message: &str) -> Failure {
    (status, Json(json!({ "error": message })))
}

fn failure(refused: MemoryError) -> Failure {
    match refused {
        MemoryError::Invalid(_) | MemoryError::Credential => {
            error(StatusCode::BAD_REQUEST, &refused.to_string())
        }
        MemoryError::Duplicate | MemoryError::Conflict | MemoryError::Full => {
            error(StatusCode::CONFLICT, &refused.to_string())
        }
        MemoryError::NotFound => error(StatusCode::NOT_FOUND, "not found"),
        MemoryError::Database | MemoryError::InvalidData => {
            // Fixed text: the store keeps no fact or database detail.
            tracing::warn!(error = %refused, "memory operation failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn require_enabled(state: &AppState) -> Result<(), Failure> {
    if state.memory_enabled {
        Ok(())
    } else {
        Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "memory is not enabled",
        ))
    }
}

async fn bounded<T>(
    future: impl std::future::Future<Output = Result<T, MemoryError>>,
) -> Result<T, Failure> {
    match tokio::time::timeout(DB_TIMEOUT, future).await {
        Ok(result) => result.map_err(failure),
        Err(_) => {
            tracing::warn!("memory operation timed out");
            Err(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
        }
    }
}

/// Run a write with its event and audit row in a task of its own, so a
/// client that goes away cannot cut them off from a committed write. The
/// event and audit row name the audit event, fact and revision `committed`
/// reads from the result, else `event` and `id`. A write whose outcome is
/// unknown (a timeout, a database error after the commit) is audited as
/// such, the owner's apps are told to reload, and it is
/// [`MemoryError::Database`]. A refused write is audited as
/// `memory.refused` with its kind only, and announces nothing. Also the
/// chat path's writes (`device` and `user` of the chat).
pub(crate) async fn written<T, F>(
    state: &AppState,
    device: Uuid,
    user: Uuid,
    event: &'static str,
    id: String,
    write: F,
    committed: fn(&T) -> Option<(&'static str, String, u64)>,
) -> Result<T, MemoryError>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, MemoryError>> + Send + 'static,
{
    let state = state.clone();
    let task = tokio::spawn(async move {
        let (result, event, outcome, id, revision) =
            match tokio::time::timeout(DB_TIMEOUT, write).await {
                Ok(Ok(value)) => {
                    let (event, id, revision) = match committed(&value) {
                        Some((event, id, revision)) => (event, id, Some(revision)),
                        None => (event, id, None),
                    };
                    (Ok(value), event, "ok", id, revision)
                }
                Ok(Err(MemoryError::Database | MemoryError::InvalidData)) => {
                    (Err(MemoryError::Database), event, "error", id, None)
                }
                Ok(Err(refused)) => {
                    audit_refusal(&state, device, refusal_kind(&refused)).await;
                    return Err(refused);
                }
                Err(_) => {
                    tracing::warn!(event, "memory write timed out");
                    (Err(MemoryError::Database), event, "timeout", id, None)
                }
            };
        state.realtime.publish(
            user,
            Event::MemoryChanged {
                id: id.clone(),
                revision,
            },
        );
        crate::audit::record_security_event(&state, Some(device), event, outcome, Some(&id)).await;
        result
    });
    task.await.unwrap_or(Err(MemoryError::Database))
}

/// The audit event, fact and revision of an update the store committed.
pub(crate) fn updated(fact: &Fact) -> Option<(&'static str, String, u64)> {
    Some(("memory.updated", fact.id.clone(), fact.revision))
}

/// A `memory.refused` audit row with the refusal's kind as its outcome:
/// no text, no id.
pub(crate) async fn audit_refusal(state: &AppState, device: Uuid, kind: &'static str) {
    crate::audit::record_security_event(state, Some(device), "memory.refused", kind, None).await;
}

fn refusal_kind(refused: &MemoryError) -> &'static str {
    match refused {
        MemoryError::Invalid(_) => "invalid",
        MemoryError::Credential => "credential",
        MemoryError::Duplicate => "duplicate",
        MemoryError::Full => "full",
        MemoryError::NotFound => "not_found",
        MemoryError::Conflict => "conflict",
        MemoryError::Database | MemoryError::InvalidData => "error",
    }
}

fn user(authed: &Authed) -> String {
    authed.user.id.hyphenated().to_string()
}

fn fact_body(fact: &Fact) -> Value {
    let ts = |at: time::OffsetDateTime| at.format(&Rfc3339).unwrap_or_default();
    json!({
        "id": fact.id,
        "text": fact.text,
        "sensitivity": fact.sensitivity,
        "created_by": fact.created_by,
        "source_conversation_id": fact.source_conversation_id,
        "revision": fact.revision,
        "created_at": ts(fact.created_at),
        "updated_at": ts(fact.updated_at),
    })
}

fn fact_id(id: Result<Path<Uuid>, PathRejection>) -> Result<String, Failure> {
    let Path(id) = id.map_err(|_| error(StatusCode::BAD_REQUEST, "invalid memory id"))?;
    Ok(id.hyphenated().to_string())
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<usize>,
    before: Option<String>,
}

/// `GET /v1/memories`: most recently changed first; `before` (a previous
/// `next_before`) continues with older facts. `next_before` is present only
/// when more facts exist.
pub(crate) async fn list(
    authed: Authed,
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    require_enabled(&state)?;
    let Query(query) = query.map_err(|_| error(StatusCode::BAD_REQUEST, "invalid query"))?;
    let limit = match query.limit {
        None => DEFAULT_LIMIT,
        Some(limit) if (1..=MAX_LIMIT).contains(&limit) => limit,
        Some(_) => return Err(error(StatusCode::BAD_REQUEST, "limit must be 1 to 100")),
    };
    let before = match query.before.as_deref() {
        None => None,
        Some(cursor) => Some(
            decode_cursor(cursor)
                .and_then(|(at, id)| {
                    Some((at, Uuid::parse_str(&id).ok()?.hyphenated().to_string()))
                })
                .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid cursor"))?,
        ),
    };
    let before = before.as_ref().map(|(at, id)| (*at, id.as_str()));
    let user = user(&authed);
    // The owner sees every score; one more row tells whether a page follows.
    let mut facts = bounded(memory::list(&state.db, &user, 10, limit + 1, before)).await?;
    let more = facts.len() > limit;
    facts.truncate(limit);
    let mut body = json!({ "memories": facts.iter().map(fact_body).collect::<Vec<_>>() });
    if let Some(last) = facts.last().filter(|_| more) {
        body["next_before"] = encode_cursor(last.updated_at, &last.id).into();
    }
    Ok(Json(body))
}

#[derive(Deserialize)]
pub(crate) struct RevisionQuery {
    expected_revision: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FactEdit {
    text: String,
    sensitivity: i64,
}

/// `PATCH /v1/memories/{id}?expected_revision=N`: replace the text and score
/// (1 to 10; the owner may lower it here). 409 when the fact changed since
/// revision `N` or another fact already says the same.
pub(crate) async fn update(
    authed: Authed,
    State(state): State<AppState>,
    id: Result<Path<Uuid>, PathRejection>,
    revision: Result<Query<RevisionQuery>, QueryRejection>,
    body: Result<Json<FactEdit>, JsonRejection>,
) -> ApiResult {
    require_enabled(&state)?;
    let id = fact_id(id)?;
    // Revisions are positive database integers.
    let expected = revision
        .ok()
        .map(|Query(revision)| revision.expected_revision)
        .filter(|revision| (1..=i64::MAX as u64).contains(revision))
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid expected_revision"))?;
    let Json(edit) = body.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large")
        } else {
            error(StatusCode::BAD_REQUEST, "invalid request body")
        }
    })?;
    if !(1..=10).contains(&edit.sensitivity) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "sensitivity must be 1 to 10",
        ));
    }
    let (db, user, write_id) = (state.db.clone(), user(&authed), id.clone());
    let update = async move {
        let score = Some(edit.sensitivity);
        memory::update(&db, &user, &write_id, expected, &edit.text, score).await
    };
    let updated = written(
        &state,
        authed.device.id,
        authed.user.id,
        "memory.updated",
        id,
        update,
        updated,
    )
    .await
    .map_err(failure)?;
    Ok(Json(fact_body(&updated)))
}

/// `DELETE /v1/memories/{id}`: 404 for any id that is not the owner's.
pub(crate) async fn delete(
    authed: Authed,
    State(state): State<AppState>,
    id: Result<Path<Uuid>, PathRejection>,
) -> ApiResult {
    require_enabled(&state)?;
    let id = fact_id(id)?;
    let (db, user, write_id) = (state.db.clone(), user(&authed), id.clone());
    let delete = async move { memory::delete(&db, &user, &write_id, None).await };
    written(
        &state,
        authed.device.id,
        authed.user.id,
        "memory.deleted",
        id,
        delete,
        |_| None,
    )
    .await
    .map_err(failure)?;
    Ok(Json(json!({ "deleted": true })))
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;

    use super::*;

    #[test]
    fn cursors_use_the_app_cursor_charset_and_name_a_fact() {
        let at = OffsetDateTime::from_unix_timestamp_nanos(1_764_000_000_123_456_789).unwrap();
        let id = Uuid::now_v7().hyphenated().to_string();
        let cursor = encode_cursor(at, &id);
        assert!((1..=super::super::meme::MAX_CURSOR).contains(&cursor.len()));
        assert!(cursor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~:-".contains(&b)));
        assert_eq!(decode_cursor(&cursor), Some((at, id)));
    }

    #[test]
    fn store_refusals_map_to_fixed_statuses() {
        for (refused, status) in [
            (MemoryError::Invalid("x"), StatusCode::BAD_REQUEST),
            (MemoryError::Credential, StatusCode::BAD_REQUEST),
            (MemoryError::Duplicate, StatusCode::CONFLICT),
            (MemoryError::Conflict, StatusCode::CONFLICT),
            (MemoryError::NotFound, StatusCode::NOT_FOUND),
            (MemoryError::Database, StatusCode::INTERNAL_SERVER_ERROR),
            (MemoryError::InvalidData, StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            assert_eq!(failure(refused).0, status);
        }
    }
}
