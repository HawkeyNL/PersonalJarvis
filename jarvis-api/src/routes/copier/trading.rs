//! The copier broker for the owner: its state, a halt, and the limits and
//! resumes an owner device signed. Core relays; the broker decides.

use std::collections::BTreeSet;

use jarvis_copier_protocol::{
    BrokerError, Environment, EnvironmentStatus, HaltReply, MandateGrant, MandateReply,
    ResumeGrant, SignedRequest, StrategyId, StrategyStatus, MAX_REQUEST_BYTES,
};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;

use super::*;
use crate::copier::broker::{self, BrokerClient, BrokerFailure};
use crate::copier::reader;

/// Leaves room for what is put around a signed request.
pub(crate) const SIGNED_BODY_LIMIT: usize = MAX_REQUEST_BYTES - 64;
const READER_LIMIT: Duration = Duration::from_secs(5);
/// The app refuses a status with more.
const TRADES_LISTED: usize = 100;

fn broker(state: &AppState) -> Result<Arc<BrokerClient>, Failure> {
    state
        .copier_broker
        .clone()
        .ok_or_else(|| error(StatusCode::NOT_IMPLEMENTED, "the copier broker is off"))
}

/// `what` may have been carried out after a failure that says "unknown".
fn broker_failure(failure: BrokerFailure, what: &str) -> Failure {
    let refused = match failure {
        BrokerFailure::Unreachable => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "the copier broker cannot be reached; nothing was sent",
            )
        }
        BrokerFailure::Unknown | BrokerFailure::TimedOut => {
            return error(
                StatusCode::GATEWAY_TIMEOUT,
                &format!("the copier broker did not answer; it is unknown whether {what}"),
            )
        }
        BrokerFailure::Refused(refused) => refused,
    };
    let status = match refused {
        BrokerError::InvalidRequest
        | BrokerError::InvalidApproval
        | BrokerError::InvalidMandate => StatusCode::BAD_REQUEST,
        BrokerError::DeviceNotTrusted | BrokerError::InvalidSignature => StatusCode::FORBIDDEN,
        BrokerError::ApprovalExpired
        | BrokerError::ApprovalReplayed
        | BrokerError::StateChanged
        | BrokerError::EnvironmentNotEnabled
        | BrokerError::CredentialsMissing
        | BrokerError::FlattenPending
        | BrokerError::TooManyStrategies => StatusCode::CONFLICT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    error(status, &refused.to_string())
}

fn outcome<T>(result: &Result<T, BrokerFailure>, done: &'static str) -> &'static str {
    match result {
        Ok(_) => done,
        Err(BrokerFailure::Unreachable) => "unreachable",
        Err(BrokerFailure::Unknown | BrokerFailure::TimedOut) => "unknown",
        // Also given when the broker's task crashed, and a halt is raised by then.
        Err(BrokerFailure::Refused(BrokerError::StateUnavailable)) => "unknown",
        Err(BrokerFailure::Refused(_)) => "refused",
    }
}

/// Finish `work` and its audit line also when the caller is gone.
async fn finish<T: Send + 'static>(
    work: impl Future<Output = Result<T, Failure>> + Send + 'static,
) -> Result<T, Failure> {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|_| Err(unavailable()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HaltReq {
    /// Both when absent.
    environment: Option<Environment>,
    flatten: bool,
}

/// Straight to the broker. Not signed: it only reduces risk. It has no limit
/// of its own, only the general one per device, so it works when pressed again.
pub(crate) async fn halt(
    authed: Authed,
    State(state): State<AppState>,
    Json(req): Json<HaltReq>,
) -> ApiResult<HaltReply> {
    let broker = broker(&state)?;
    finish(async move {
        let halted = broker.halt(req.environment, req.flatten).await;
        let unsaved = |reply: &HaltReply| {
            let asked = broker::asked(reply, req.environment);
            asked.iter().any(|state| !state.persisted)
        };
        let outcome = match &halted {
            // It holds until the broker restarts.
            Ok(reply) if unsaved(reply) => "halted_unsaved",
            halted => outcome(halted, "halted"),
        };
        // The answer does not wait for the database.
        tokio::spawn(async move {
            let scope = req.environment.map_or("both", environment_name);
            let detail = format!("{scope}:flatten={}", req.flatten);
            let device = Some(authed.device.id);
            record_security_event(&state, device, "copier.halt", outcome, Some(&detail)).await;
        });
        halted
            .map(Json)
            .map_err(|failure| broker_failure(failure, "it has halted; halt again"))
    })
    .await
}

fn environment_name(environment: Environment) -> &'static str {
    match environment {
        Environment::Simulation => "simulation",
        Environment::Production => "production",
    }
}

/// Refuse early what is no signed request of this session's device. What is
/// sent on is `raw` itself; only the broker can verify it.
fn check_signed<G: DeserializeOwned>(authed: &Authed, raw: &RawValue) -> Result<G, Failure> {
    let signed: SignedRequest<G> =
        serde_json::from_str(raw.get()).map_err(|_| bad_request("invalid approval"))?;
    if (signed.user_id, signed.device_id) != (authed.user.id, authed.device.id) {
        return Err(bad_request("invalid approval"));
    }
    Ok(signed.operation)
}

/// Lift the halt of one environment, as signed by this device.
pub(crate) async fn resume(
    authed: Authed,
    State(state): State<AppState>,
    Json(raw): Json<Box<RawValue>>,
) -> ApiResult<HaltReply> {
    let broker = broker(&state)?;
    throttle(&state, &authed, "copier-write", WRITES_PER_MIN)?;
    let grant: ResumeGrant = check_signed(&authed, &raw)?;
    finish(async move {
        let resumed = broker.resume(&raw, &grant).await;
        record_security_event(
            &state,
            Some(authed.device.id),
            "copier.resume",
            outcome(&resumed, "resumed"),
            Some(environment_name(grant.environment)),
        )
        .await;
        resumed
            .map(Json)
            .map_err(|failure| broker_failure(failure, "trading has resumed"))
    })
    .await
}

/// Enable a strategy with the limits this device signed.
pub(crate) async fn set_mandate(
    authed: Authed,
    State(state): State<AppState>,
    Json(raw): Json<Box<RawValue>>,
) -> ApiResult<StrategyStatus> {
    let broker = broker(&state)?;
    throttle(&state, &authed, "copier-write", WRITES_PER_MIN)?;
    let grant: MandateGrant = check_signed(&authed, &raw)?;
    finish(async move {
        let set = broker.set_mandate(&raw, &grant).await;
        let environment = environment_name(grant.mandate.environment);
        record_security_event(
            &state,
            Some(authed.device.id),
            "copier.mandate.set",
            outcome(&set, "enabled"),
            Some(&format!("{}:{environment}", grant.strategy_id.as_str())),
        )
        .await;
        set.map(Json)
            .map_err(|failure| broker_failure(failure, "the limits were set"))
    })
    .await
}

/// The limits and the hash a new approval has to name, from one read.
pub(crate) async fn mandate(
    authed: Authed,
    State(state): State<AppState>,
    Path((strategy, environment)): Path<(String, Environment)>,
) -> ApiResult<MandateReply> {
    let broker = broker(&state)?;
    throttle(&state, &authed, "copier-list", LISTS_PER_MIN)?;
    let strategy = StrategyId::try_from(strategy).map_err(bad_request)?;
    let read = broker.mandate(&strategy, environment).await;
    read.map(Json)
        .map_err(|failure| broker_failure(failure, "there are limits"))
}

#[derive(Deserialize)]
pub(crate) struct SymbolsQuery {
    environment: Environment,
}

pub(crate) async fn symbols(
    authed: Authed,
    State(state): State<AppState>,
    Query(query): Query<SymbolsQuery>,
) -> ApiResult {
    let broker = broker(&state)?;
    throttle(&state, &authed, "copier-list", LISTS_PER_MIN)?;
    let symbols = broker
        .symbols(query.environment)
        .await
        .map_err(|failure| broker_failure(failure, "WEEX can be reached"))?;
    Ok(Json(json!({ "symbols": symbols })))
}

/// Read from the broker and the ingest every time. A part that does not
/// answer is null, with the reason in `issues`.
pub(crate) async fn status(_authed: Authed, State(state): State<AppState>) -> ApiResult {
    let broker = broker(&state)?;
    // Before the reads, so the report never looks newer than it is.
    let as_of_ms = ms(OffsetDateTime::now_utc());
    let (answer, (reader, reader_issue), stops) = tokio::join!(
        broker.status(),
        reader_part(&state),
        unfinished_stops(&state)
    );
    let mut issues: Vec<Value> = reader_issue.into_iter().map(Value::from).collect();
    if stops.is_err() {
        issues.push("stops_unknown".into());
    }
    let mut live_enabled = false;
    let mut parts = [None, None];
    match answer {
        Ok(answer) => {
            live_enabled = answer.live_enabled;
            issues.extend(answer.issues.iter().map(|issue| json!(issue)));
            let environments = [&answer.simulation, &answer.production];
            if environments.iter().any(|e| e.trades.len() > TRADES_LISTED) {
                issues.push("trades_not_all_listed".into());
            }
            parts = environments.map(|e| Some(environment_part(e)));
        }
        Err(failure) => {
            tracing::warn!(?failure, "the copier broker gave no status");
            issues.push(
                match failure {
                    BrokerFailure::TimedOut => "broker_timeout",
                    BrokerFailure::Refused(BrokerError::Busy) => "broker_busy",
                    _ => "broker_unavailable",
                }
                .into(),
            );
        }
    }
    let [simulation, production] = parts;
    Ok(Json(json!({
        "enabled": true, "as_of_ms": as_of_ms, "live_enabled": live_enabled,
        "issues": issues, "reader": reader,
        "simulation": simulation, "production": production,
        "stops": stops.ok(),
    })))
}

/// The stopped channels of which an entry may still open or rest, or of which
/// the broker gave up on an order.
async fn unfinished_stops(state: &AppState) -> Result<Vec<Value>, Failure> {
    let channels = bounded(store::channels(&state.db), store_failure).await?;
    let open = bounded(store::open_dispatches(&state.db, None), store_failure).await?;
    let mut stops = Vec::new();
    for channel in channels.iter().filter(|c| c.active_version.is_none()) {
        let open = open.iter().filter(|row| row.channel_id == channel.id);
        let open: Vec<_> = open.cloned().collect();
        let done = ENVIRONMENTS.iter().all(|&environment| {
            let stop = StopState::of(&open, environment);
            stop.resting_entries_cancelled && !stop.order_unresolved
        });
        if !done {
            let mut stop = stop_report(Some(&open));
            stop["channel_id"] = channel.id.as_str().into();
            stops.push(stop);
        }
    }
    Ok(stops)
}

fn environment_part(status: &EnvironmentStatus) -> Value {
    let strategies: Vec<Value> = status
        .strategies
        .iter()
        .map(|s| {
            json!({
                "id": s.id, "enabled": s.enabled, "expires_at_ms": s.expires_at_ms,
                "disabled_reason": s.disabled_reason,
            })
        })
        .collect();
    let account = &status.account;
    let equity = account.balance.map(|balance| balance.equity);
    json!({
        "available": status.available, "credentials": status.credentials,
        "halted": status.halted, "flatten_pending": status.flatten_pending,
        "halt_persisted": status.halt_persisted, "halt_sha256": status.halt_sha256,
        "reconciled": status.reconciled, "strategies": strategies,
        // Every open one comes first.
        "trades": status.trades.iter().take(TRADES_LISTED).collect::<Vec<_>>(),
        "account": {
            "equity": equity, "pnl_24h": account.pnl_24h, "pnl_7d": account.pnl_7d,
            "daily_used_pct": used_pct(account.daily_used, equity),
            "weekly_used_pct": used_pct(account.weekly_used, equity),
            // Each strategy has its own, in its mandate.
            "daily_limit_pct": null, "weekly_limit_pct": null, "max_open_trades": null,
            "as_of_ms": account.balance.map(|balance| balance.read_at_ms),
        },
    })
}

/// The broker counts a limit as a percentage of the equity.
fn used_pct(used: Decimal, equity: Option<Decimal>) -> Option<Decimal> {
    let equity = equity.filter(|equity| *equity > Decimal::ZERO)?;
    let pct = used
        .checked_div(equity)?
        .checked_mul(Decimal::ONE_HUNDRED)?;
    Some(pct.round_dp(2))
}

/// What the ingest says of itself, and whether it follows exactly the active
/// channels.
async fn reader_part(state: &AppState) -> (Option<Value>, Option<&'static str>) {
    let Some(copier) = &state.copier else {
        return (None, Some("ingest_off"));
    };
    let wanted = tokio::time::timeout(READER_LIMIT, reader::wanted(&state.db));
    let (status, wanted) = tokio::join!(copier.ingest.status(READER_LIMIT), wanted);
    let Ok(status) = status else {
        return (None, Some("ingest_unavailable"));
    };
    let mut issues = status.issues;
    let followed: BTreeSet<_> = status.channels.into_iter().collect();
    match wanted {
        Ok(Ok(wanted)) if wanted == followed => {}
        Ok(Ok(_)) => issues.push("channel_list_not_applied".into()),
        _ => issues.push("channel_list_unknown".into()),
    }
    let reader = json!({ "state": status.state, "issues": issues });
    (Some(reader), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_audit_says_refused_only_when_nothing_was_done() {
        let of = |error| outcome::<()>(&Err(BrokerFailure::Refused(error)), "halted");
        assert_eq!(of(BrokerError::StateUnavailable), "unknown");
        assert_eq!(of(BrokerError::EnvironmentNotEnabled), "refused");
    }

    #[test]
    fn what_is_used_is_a_share_of_the_equity() {
        let pct = |used: i64, equity: Option<i64>| {
            used_pct(used.into(), equity.map(Decimal::from)).map(|pct| pct.to_string())
        };
        assert_eq!(pct(1, Some(300)).as_deref(), Some("0.33"));
        assert_eq!(pct(30, Some(1000)).as_deref(), Some("3.00"));
        assert_eq!(pct(30, Some(0)), None);
        assert_eq!(pct(30, Some(-5)), None);
        assert_eq!(pct(30, None), None);
        assert_eq!(used_pct(Decimal::MAX, Some(Decimal::new(1, 28))), None);
    }
}
