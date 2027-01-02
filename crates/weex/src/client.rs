//! Signed HTTP transport over the endpoint allowlist.

use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{HeaderValue, CONTENT_TYPE, RETRY_AFTER};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use crate::types::{
    ClosePositionRequest, IsolatedLeverageRequest, MarginTypeRequest, OneOrMany, RawAck,
    RiskLimits, ServerTime,
};
use crate::{
    sign, AlgoOrder, Balance, BookTicker, CancelTarget, CloseAck, Credentials, Endpoint,
    Environment, ExchangeInfo, ModifyTpSlRequest, Order, OrderAck, OrderRequest, Position, Symbol,
    SymbolConfig, TpSlRequest, WeexError, NO_ORDER_ID, UNCLEAR_CODE,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for one response body, enforced while reading.
/// The contract list of all symbols is the largest reply.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_MESSAGE_CHARS: usize = 256;

/// WEEX error codes that do not prove a state-changing request failed.
fn ambiguous_code(code: i64) -> bool {
    matches!(code, -1000 | -1054)
}

/// A concrete WEEX rejection code: negative and not a generic internal error.
/// A missing or unparsable code never proves that a request did not run.
fn definite_code(code: Option<i64>) -> bool {
    code.is_some_and(|code| code < 0 && !ambiguous_code(code))
}

/// WEEX futures client for one API key. All calls are typed; there is no
/// generic request method.
pub struct Client {
    http: reqwest::Client,
    environment: Environment,
    base_url: String,
    credentials: Credentials,
    /// One bit for each kind of signed read that WEEX last refused.
    refused_reads: AtomicU32,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("environment", &self.environment)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// HTTPS only, verified TLS (rustls), no redirects, bounded time.
    #[cfg(not(any(test, feature = "test-util")))]
    pub fn new(environment: Environment, credentials: Credentials) -> Result<Self, WeexError> {
        Self::build(
            environment,
            environment.base_url().to_owned(),
            credentials,
            true,
            REQUEST_TIMEOUT,
        )
    }

    /// A test build cannot make a client for WEEX: this one only knows port 1
    /// of this machine, where nothing listens.
    #[cfg(any(test, feature = "test-util"))]
    pub fn new(environment: Environment, credentials: Credentials) -> Result<Self, WeexError> {
        Self::loopback(environment, credentials, 1, REQUEST_TIMEOUT)
    }

    /// Client for a fake WEEX on this machine: plain HTTP to
    /// `127.0.0.1:port` and nothing else.
    #[cfg(any(test, feature = "test-util"))]
    pub fn loopback(
        environment: Environment,
        credentials: Credentials,
        port: u16,
        timeout: Duration,
    ) -> Result<Self, WeexError> {
        let base_url = format!("http://127.0.0.1:{port}");
        Self::build(environment, base_url, credentials, false, timeout)
    }

    fn build(
        environment: Environment,
        base_url: String,
        credentials: Credentials,
        https_only: bool,
        timeout: Duration,
    ) -> Result<Self, WeexError> {
        let http = reqwest::Client::builder()
            .https_only(https_only)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(timeout)
            .user_agent(concat!("jarvis-weex/", env!("CARGO_PKG_VERSION")))
            .no_proxy()
            .build()
            .map_err(|error| WeexError::Http(error.without_url()))?;
        Ok(Self {
            http,
            environment,
            base_url,
            credentials,
            refused_reads: AtomicU32::new(0),
        })
    }

    pub fn environment(&self) -> Environment {
        self.environment
    }

    // ---- market data ----

    /// Server time in Unix milliseconds. Signed requests fail when the local
    /// clock is more than 30 s off.
    pub async fn server_time(&self) -> Result<u64, WeexError> {
        let time: ServerTime = self.call(Endpoint::ServerTime, &[], None).await?;
        Ok(time.server_time)
    }

    pub async fn exchange_info(&self, symbol: Option<&Symbol>) -> Result<ExchangeInfo, WeexError> {
        let query = symbol.map(|s| ("symbol", s.to_string()));
        self.call(Endpoint::ExchangeInfo, query.as_slice(), None)
            .await
    }

    /// The brackets of `symbol`. An error when the answer is not exactly as
    /// documented, see [`RiskLimits::is_complete`].
    pub async fn risk_limits(&self, symbol: &Symbol) -> Result<RiskLimits, WeexError> {
        let query = [("symbol", symbol.to_string())];
        let limits: Vec<RiskLimits> = self.call(Endpoint::RiskLimits, &query, None).await?;
        limits
            .into_iter()
            .find(|limits| limits.symbol == symbol.as_str())
            .filter(RiskLimits::is_complete)
            .ok_or(WeexError::InvalidInput(
                "risk limits are missing or not as documented",
            ))
    }

    pub async fn book_ticker(&self, symbol: &Symbol) -> Result<BookTicker, WeexError> {
        let tickers: OneOrMany<BookTicker> = self
            .call(
                Endpoint::BookTicker,
                &[("symbol", symbol.to_string())],
                None,
            )
            .await?;
        tickers
            .into_vec()
            .into_iter()
            .find(|t| t.symbol == symbol.as_str())
            .ok_or(WeexError::Rejected {
                http_status: 200,
                code: None,
                message: "no ticker for the requested symbol".into(),
            })
    }

    // ---- account reads ----

    pub async fn balances(&self) -> Result<Vec<Balance>, WeexError> {
        self.call(Endpoint::Balance, &[], None).await
    }

    pub async fn positions(&self) -> Result<Vec<Position>, WeexError> {
        self.call(Endpoint::Positions, &[], None).await
    }

    /// Margin mode and leverage currently set for `symbol`.
    pub async fn symbol_config(&self, symbol: &Symbol) -> Result<SymbolConfig, WeexError> {
        let configs: OneOrMany<SymbolConfig> = self
            .call(
                Endpoint::SymbolConfig,
                &[("symbol", symbol.to_string())],
                None,
            )
            .await?;
        configs
            .into_vec()
            .into_iter()
            .find(|c| c.symbol == symbol.as_str())
            .ok_or(WeexError::Rejected {
                http_status: 200,
                code: None,
                message: "no configuration for the requested symbol".into(),
            })
    }

    /// Open regular orders, 100 per page; `page` starts at 0.
    pub async fn open_orders(
        &self,
        symbol: Option<&Symbol>,
        page: u32,
    ) -> Result<Vec<Order>, WeexError> {
        let query = paged(symbol, page, None, None);
        self.call(Endpoint::OpenOrders, &query, None).await
    }

    /// Open conditional (TP/SL) orders, 100 per page; `page` starts at 1.
    pub async fn open_algo_orders(
        &self,
        symbol: Option<&Symbol>,
        page: u32,
    ) -> Result<Vec<AlgoOrder>, WeexError> {
        if page == 0 {
            return Err(WeexError::InvalidInput(
                "conditional order pages start at 1",
            ));
        }
        let query = paged(symbol, page, None, None);
        self.call(Endpoint::OpenAlgoOrders, &query, None).await
    }

    /// One order by exchange id. WEEX cannot look orders up by client id
    /// here; scan [`Self::open_orders`] and [`Self::order_history`] for that.
    pub async fn order(&self, order_id: u64) -> Result<Order, WeexError> {
        self.call(
            Endpoint::OrderInfo,
            &[("orderId", order_id.to_string())],
            None,
        )
        .await
    }

    /// Order history, 100 per page; `page` starts at 0. WEEX allows at most
    /// 90 days between `start_ms` and `end_ms`.
    pub async fn order_history(
        &self,
        symbol: Option<&Symbol>,
        start_ms: Option<u64>,
        end_ms: Option<u64>,
        page: u32,
    ) -> Result<Vec<Order>, WeexError> {
        let query = paged(symbol, page, start_ms, end_ms);
        self.call(Endpoint::OrderHistory, &query, None).await
    }

    // ---- trading ----

    pub async fn place_order(&self, request: &OrderRequest) -> Result<OrderAck, WeexError> {
        request.validate()?;
        let ack: RawAck = self
            .call(Endpoint::PlaceOrder, &[], Some(json(request)?))
            .await?;
        if ack.success
            && !ack.client_order_id.is_empty()
            && ack.client_order_id != request.new_client_order_id.as_str()
        {
            return Err(WeexError::OutcomeUnknown(
                "acknowledgement names a different client order id",
            ));
        }
        order_ack(ack)
    }

    pub async fn place_tp_sl(&self, request: &TpSlRequest) -> Result<OrderAck, WeexError> {
        request.validate()?;
        let acks: Vec<RawAck> = self
            .call(Endpoint::PlaceTpSlOrder, &[], Some(json(request)?))
            .await?;
        order_ack(single(acks)?)
    }

    pub async fn modify_tp_sl(&self, request: &ModifyTpSlRequest) -> Result<(), WeexError> {
        request.validate()?;
        let ack: RawAck = self
            .call(Endpoint::ModifyTpSlOrder, &[], Some(json(request)?))
            .await?;
        check_ack(ack).map(drop)
    }

    /// WEEX also answers -1054 (otherwise a generic system error) for an order
    /// that no longer exists, so that case surfaces as
    /// [`WeexError::OutcomeUnknown`]: check [`Self::order`] or
    /// [`Self::open_orders`] instead of repeating the cancel.
    pub async fn cancel_order(&self, target: &CancelTarget) -> Result<OrderAck, WeexError> {
        let query = match target {
            CancelTarget::OrderId(id) => ("orderId", id.to_string()),
            CancelTarget::ClientOrderId(id) => ("origClientOrderId", id.to_string()),
        };
        let ack: RawAck = self.call(Endpoint::CancelOrder, &[query], None).await?;
        order_ack(ack)
    }

    pub async fn cancel_algo_order(&self, order_id: u64) -> Result<OrderAck, WeexError> {
        let ack: RawAck = self
            .call(
                Endpoint::CancelAlgoOrder,
                &[("orderId", order_id.to_string())],
                None,
            )
            .await?;
        order_ack(ack)
    }

    /// Market-close one position. Symbol and position id are both required:
    /// the endpoint closes every position of the account without them.
    pub async fn close_position(
        &self,
        symbol: &Symbol,
        position_id: u64,
    ) -> Result<CloseAck, WeexError> {
        if position_id == 0 {
            return Err(WeexError::InvalidInput("position id must be non-zero"));
        }
        let body = json(&ClosePositionRequest {
            symbol,
            position_id,
        })?;
        let acks: Vec<RawAck> = self.call(Endpoint::ClosePosition, &[], Some(body)).await?;
        let ack = check_ack(single(acks)?)?;
        if ack.position_id != Some(position_id) {
            return Err(WeexError::OutcomeUnknown(
                "close acknowledged for a different position",
            ));
        }
        Ok(CloseAck {
            position_id,
            order_id: ack.success_order_id,
        })
    }

    /// Set isolated leverage for both sides of `symbol`. Fails unless WEEX
    /// confirms ISOLATED margin and exactly `leverage` on both sides.
    pub async fn set_isolated_leverage(
        &self,
        symbol: &Symbol,
        leverage: u32,
    ) -> Result<SymbolConfig, WeexError> {
        if leverage == 0 {
            return Err(WeexError::InvalidInput("leverage must be at least 1"));
        }
        let body = json(&IsolatedLeverageRequest {
            symbol,
            margin_type: "ISOLATED",
            isolated_long_leverage: leverage.to_string(),
            isolated_short_leverage: leverage.to_string(),
        })?;
        let ack: SymbolConfig = self.call(Endpoint::SetLeverage, &[], Some(body)).await?;
        let requested = Some(Decimal::from(leverage));
        if ack.symbol != symbol.as_str()
            || ack.margin_type != "ISOLATED"
            || ack.isolated_long_leverage != requested
            || ack.isolated_short_leverage != requested
        {
            return Err(WeexError::OutcomeUnknown(
                "WEEX did not confirm the requested isolated leverage",
            ));
        }
        Ok(ack)
    }

    /// Switch `symbol` to isolated margin. Cross margin is not offered.
    pub async fn set_isolated_margin(&self, symbol: &Symbol) -> Result<(), WeexError> {
        let body = json(&MarginTypeRequest {
            symbol,
            margin_type: "ISOLATED",
        })?;
        let ack: Value = self.call(Endpoint::SetMarginType, &[], Some(body)).await?;
        // `api_error` already refused other codes; a missing code is no proof.
        match ack.get("code") {
            Some(Value::String(code)) if code.trim() == "200" => Ok(()),
            Some(Value::Number(code)) if code.as_i64() == Some(200) => Ok(()),
            _ => Err(WeexError::OutcomeUnknown(
                "WEEX did not confirm the margin type change",
            )),
        }
    }

    // ---- transport ----

    /// WEEX refused the key at the last answer to some kind of signed read.
    /// Only that kind of read clears it, when it works again: a key can lack
    /// one permission, and no answer says nothing about it. All reads of orders
    /// are one kind.
    pub fn is_key_refused(&self) -> bool {
        self.refused_reads.load(Ordering::SeqCst) != 0
    }

    /// The same for the reads that every open trade is watched with: positions
    /// and conditional orders. The others can stay refused for long after one
    /// wrong refusal, because no pass needs them.
    pub fn is_watch_refused(&self) -> bool {
        let watch = 1 << Endpoint::Positions as u32 | 1 << Endpoint::OpenAlgoOrders as u32;
        self.refused_reads.load(Ordering::SeqCst) & watch != 0
    }

    /// The same for the reads of orders, which share one mark.
    pub fn is_order_read_refused(&self) -> bool {
        self.refused_reads.load(Ordering::SeqCst) & (1 << Endpoint::OrderInfo as u32) != 0
    }

    async fn call<T: DeserializeOwned>(
        &self,
        endpoint: Endpoint,
        query: &[(&str, String)],
        body: Option<String>,
    ) -> Result<T, WeexError> {
        let sent = self
            .send(endpoint, &query_string(query), body.unwrap_or_default())
            .await;
        let read = sent.and_then(|bytes| {
            serde_json::from_slice(&bytes).map_err(|error| {
                if endpoint.mutates() {
                    WeexError::OutcomeUnknown("accepted response has an unexpected shape")
                } else {
                    WeexError::Decode(error)
                }
            })
        });
        // The list and the history of orders are only read when an order is not
        // readable by its id, so a working read by id clears their refusal too.
        let kind = match endpoint {
            Endpoint::OpenOrders | Endpoint::OrderHistory => Endpoint::OrderInfo,
            other => other,
        };
        let kind = 1 << kind as u32;
        match &read {
            Err(WeexError::KeyRefused(_)) => self.refused_reads.fetch_or(kind, Ordering::SeqCst),
            Ok(_) => self.refused_reads.fetch_and(!kind, Ordering::SeqCst),
            Err(_) => 0,
        };
        read
    }

    async fn send(
        &self,
        endpoint: Endpoint,
        query: &str,
        body: String,
    ) -> Result<Vec<u8>, WeexError> {
        let method = endpoint.method();
        let path = endpoint.path();
        let url = if query.is_empty() {
            format!("{}{path}", self.base_url)
        } else {
            format!("{}{path}?{query}", self.base_url)
        };
        let mut request = self
            .http
            .request(method.into(), url)
            .header(CONTENT_TYPE, "application/json");
        if endpoint.signed() {
            let timestamp = now_ms()?;
            let signature = sign(
                self.credentials.secret.as_bytes(),
                timestamp,
                method,
                path,
                query,
                &body,
            );
            request = request
                .header("ACCESS-KEY", sensitive(&self.credentials.key)?)
                .header("ACCESS-SIGN", sensitive(&signature)?)
                .header("ACCESS-TIMESTAMP", timestamp.to_string())
                .header(
                    "ACCESS-PASSPHRASE",
                    sensitive(&self.credentials.passphrase)?,
                );
        }
        if !body.is_empty() {
            request = request.body(body);
        }
        let mutates = endpoint.mutates();
        let response = request
            .send()
            .await
            .map_err(|error| send_failure(mutates, error))?;
        let status = response.status().as_u16();
        let retry_after_secs = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        // A refused change keeps its own error: what that proves is decided
        // from its answer.
        if endpoint.signed() && !mutates && matches!(status, 401 | 403) {
            return Err(WeexError::KeyRefused(status));
        }
        let body = read_capped(response).await;
        interpret(mutates, status, retry_after_secs, body)
    }
}

fn json<T: Serialize>(value: &T) -> Result<String, WeexError> {
    serde_json::to_string(value).map_err(WeexError::Decode)
}

fn sensitive(value: &str) -> Result<HeaderValue, WeexError> {
    let mut header = HeaderValue::from_str(value)
        .map_err(|_| WeexError::InvalidInput("credential is not a valid header value"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn now_ms() -> Result<u64, WeexError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .ok_or(WeexError::InvalidInput("system clock is before 1970"))
}

/// Values are validated symbols, client ids and integers: none needs
/// percent-encoding, so the signed query equals the one sent.
fn query_string(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn paged(
    symbol: Option<&Symbol>,
    page: u32,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
) -> Vec<(&'static str, String)> {
    let mut query = Vec::with_capacity(5);
    if let Some(symbol) = symbol {
        query.push(("symbol", symbol.to_string()));
    }
    if let Some(start) = start_ms {
        query.push(("startTime", start.to_string()));
    }
    if let Some(end) = end_ms {
        query.push(("endTime", end.to_string()));
    }
    query.push(("limit", "100".to_owned()));
    query.push(("page", page.to_string()));
    query
}

/// Read a response body, refusing more than [`MAX_BODY_BYTES`] while reading.
async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, WeexError> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY_BYTES as u64)
    {
        return Err(WeexError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| WeexError::Http(error.without_url()))?
    {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(WeexError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A send error proves the request never left only when connecting failed.
/// Anything later (timeout, reset, body error) may follow a received request.
fn send_failure(mutates: bool, error: reqwest::Error) -> WeexError {
    if mutates && !(error.is_connect() || error.is_builder()) {
        WeexError::OutcomeUnknown("no response to a state-changing request")
    } else {
        WeexError::Http(error.without_url())
    }
}

/// Map status and body to success or a typed error. For state-changing
/// requests only 4xx (except 408) and 2xx bodies with a concrete negative
/// WEEX error code count as definite rejections; 5xx, 3xx, 408, unreadable
/// bodies, unparsable codes and the generic internal error codes leave the
/// outcome unknown.
fn interpret(
    mutates: bool,
    status: u16,
    retry_after_secs: Option<u64>,
    body: Result<Vec<u8>, WeexError>,
) -> Result<Vec<u8>, WeexError> {
    if status == 429 {
        return Err(WeexError::RateLimited { retry_after_secs });
    }
    let success = (200..300).contains(&status);
    let rejected_by_status = (400..500).contains(&status) && status != 408;
    let body = match body {
        Ok(body) => body,
        Err(_) if mutates && !rejected_by_status => {
            return Err(WeexError::OutcomeUnknown("response body unreadable"))
        }
        Err(error) if success => return Err(error),
        Err(_) => {
            return Err(WeexError::Rejected {
                http_status: status,
                code: None,
                message: String::new(),
            })
        }
    };
    let api_error = api_error(&body);
    if success && api_error.is_none() {
        return Ok(body);
    }
    let (code, message) = api_error.unwrap_or_default();
    let definite = if rejected_by_status {
        !code.is_some_and(ambiguous_code)
    } else {
        success && definite_code(code)
    };
    if mutates && !definite {
        return Err(WeexError::OutcomeUnknown(
            if status < 500 && code.is_some() {
                UNCLEAR_CODE
            } else {
                "WEEX did not confirm whether the request ran"
            },
        ));
    }
    Err(WeexError::Rejected {
        http_status: status,
        code,
        message,
    })
}

/// `{"code": …, "msg": …}` with a code other than 0 or 200.
fn api_error(body: &[u8]) -> Option<(Option<i64>, String)> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object()?;
    let code = object.get("code")?;
    let parsed = match code {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    if matches!(parsed, Some(0 | 200)) {
        return None;
    }
    let message = object
        .get("msg")
        .or_else(|| object.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some((parsed, clean_message(message)))
}

/// Server text for logs: printable characters only, bounded length.
fn clean_message(message: &str) -> String {
    message
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_ERROR_MESSAGE_CHARS)
        .collect()
}

fn single(acks: Vec<RawAck>) -> Result<RawAck, WeexError> {
    let mut acks = acks.into_iter();
    match (acks.next(), acks.next()) {
        (Some(ack), None) => Ok(ack),
        _ => Err(WeexError::OutcomeUnknown(
            "expected exactly one acknowledgement",
        )),
    }
}

fn check_ack(ack: RawAck) -> Result<RawAck, WeexError> {
    if ack.success {
        return Ok(ack);
    }
    let code = ack.error_code.trim().parse::<i64>().ok();
    if !definite_code(code) {
        return Err(WeexError::OutcomeUnknown(UNCLEAR_CODE));
    }
    Err(WeexError::Rejected {
        http_status: 200,
        code,
        message: clean_message(&ack.error_message),
    })
}

fn order_ack(ack: RawAck) -> Result<OrderAck, WeexError> {
    let ack = check_ack(ack)?;
    ack.order_id
        .map(|order_id| OrderAck { order_id })
        .ok_or(WeexError::OutcomeUnknown(NO_ORDER_ID))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClientOrderId, Method, OrderType, PositionSide, Side, TimeInForce};
    use std::str::FromStr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn creds() -> Credentials {
        Credentials::new("test-key".into(), "test-secret".into(), "test-pass".into()).unwrap()
    }

    fn rejected(result: Result<Vec<u8>, WeexError>) -> (u16, Option<i64>) {
        match result {
            Err(WeexError::Rejected {
                http_status, code, ..
            }) => (http_status, code),
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    fn unknown(result: Result<Vec<u8>, WeexError>) -> bool {
        matches!(result, Err(WeexError::OutcomeUnknown(_)))
    }

    #[test]
    fn interpret_classifies_definite_and_unknown_outcomes() {
        let err = br#"{"code":-1121,"msg":"Invalid symbol."}"#.to_vec();
        assert_eq!(
            rejected(interpret(true, 400, None, Ok(err.clone()))),
            (400, Some(-1121))
        );
        assert_eq!(
            rejected(interpret(false, 400, None, Ok(err))),
            (400, Some(-1121))
        );
        // 2xx carrying an error code is a rejection too.
        let err200 = br#"{"code":"-1160","msg":"Decimal precision error."}"#.to_vec();
        assert_eq!(
            rejected(interpret(true, 200, None, Ok(err200))),
            (200, Some(-1160))
        );
        // A 2xx error body without a concrete negative code proves nothing.
        for body in [
            &br#"{"code":"SUCCESS","msg":"?"}"#[..],
            br#"{"code":null}"#,
            br#"{"code":1}"#,
        ] {
            assert!(unknown(interpret(true, 200, None, Ok(body.to_vec()))));
        }
        // The documented margin-type success body.
        let ok = br#"{"code":"200","msg":"success","requestTime":1}"#.to_vec();
        assert!(interpret(true, 200, None, Ok(ok)).is_ok());

        // Server errors, 408 and internal error codes leave a mutation unknown.
        assert!(unknown(interpret(true, 500, None, Ok(Vec::new()))));
        assert!(unknown(interpret(true, 502, None, Ok(b"<html>".to_vec()))));
        assert!(unknown(interpret(true, 408, None, Ok(Vec::new()))));
        assert!(unknown(interpret(true, 302, None, Ok(Vec::new()))));
        let internal = br#"{"code":-1054,"msg":"System error"}"#.to_vec();
        assert!(unknown(interpret(true, 400, None, Ok(internal.clone()))));
        assert!(unknown(interpret(
            true,
            200,
            None,
            Err(WeexError::TooLarge)
        )));
        // The same failures on a read are ordinary errors.
        assert_eq!(rejected(interpret(false, 500, None, Ok(Vec::new()))).0, 500);
        assert_eq!(
            rejected(interpret(false, 400, None, Ok(internal))).1,
            Some(-1054)
        );
        assert!(matches!(
            interpret(false, 200, None, Err(WeexError::TooLarge)),
            Err(WeexError::TooLarge)
        ));

        assert!(matches!(
            interpret(true, 429, Some(10), Ok(Vec::new())),
            Err(WeexError::RateLimited {
                retry_after_secs: Some(10)
            })
        ));
    }

    #[test]
    fn an_unclear_answer_is_not_an_outage() {
        let code = |code: i64| Ok(format!(r#"{{"code":{code},"msg":"?"}}"#).into_bytes());
        for (status, body, answer) in [
            (200, code(-1054), true),
            (400, code(-1054), true),
            (400, code(-2011), true),
            (500, code(-1000), false),
            (503, Ok(Vec::new()), false),
            (408, Ok(Vec::new()), false),
            (429, Ok(Vec::new()), false),
            (200, Err(WeexError::TooLarge), false),
        ] {
            let error = interpret(true, status, None, body).unwrap_err();
            assert_eq!(error.is_answer(), answer, "{status} {error:?}");
        }
        for (ack, answer) in [
            (r#"{"success":false,"errorCode":"-1000"}"#, true),
            (r#"{"success":true}"#, true),
        ] {
            let error = order_ack(serde_json::from_str(ack).unwrap()).unwrap_err();
            assert_eq!(error.is_answer(), answer, "{error:?}");
        }
    }

    #[test]
    fn acknowledgements_are_checked() {
        let ack = |json: &str| serde_json::from_str::<RawAck>(json).unwrap();
        assert_eq!(
            order_ack(ack(r#"{"success":true,"orderId":"42"}"#)).unwrap(),
            OrderAck { order_id: 42 }
        );
        match order_ack(ack(
            r#"{"success":false,"errorCode":"-1121","errorMessage":"Invalid\nsymbol"}"#,
        )) {
            Err(WeexError::Rejected { code, message, .. }) => {
                assert_eq!(code, Some(-1121));
                assert_eq!(message, "Invalidsymbol");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            order_ack(ack(r#"{"success":false,"errorCode":"-1000"}"#)),
            Err(WeexError::OutcomeUnknown(_))
        ));
        for refused in [
            r#"{"success":false,"errorCode":"SYSTEM_ERROR"}"#,
            r#"{"success":false,"errorCode":""}"#,
            r#"{"success":false,"errorMessage":"position not found"}"#,
        ] {
            assert!(matches!(
                order_ack(ack(refused)),
                Err(WeexError::OutcomeUnknown(_))
            ));
        }
        assert!(matches!(
            order_ack(ack(r#"{"success":true}"#)),
            Err(WeexError::OutcomeUnknown(_))
        ));
        assert!(matches!(
            single(Vec::new()),
            Err(WeexError::OutcomeUnknown(_))
        ));
    }

    #[test]
    fn query_values_survive_url_parsing_unchanged() {
        let id = ClientOrderId::new("jc.a:b/c_d-E").unwrap();
        let query = query_string(&[
            ("origClientOrderId", id.to_string()),
            ("symbol", "BTCUSDT".into()),
        ]);
        let url = reqwest::Url::parse(&format!("https://api-sim.weex.com/capi/v3/order?{query}"))
            .unwrap();
        assert_eq!(url.query(), Some(query.as_str()));
    }

    fn order() -> OrderRequest {
        OrderRequest {
            symbol: Symbol::new("BTCUSDT").unwrap(),
            side: Side::Buy,
            position_side: PositionSide::Long,
            order_type: OrderType::Limit,
            time_in_force: Some(TimeInForce::Ioc),
            quantity: Decimal::from_str("0.01").unwrap(),
            price: Some(Decimal::from(69_000)),
            new_client_order_id: ClientOrderId::new("jc0001").unwrap(),
            tp_trigger_price: None,
            sl_trigger_price: Some(Decimal::from(68_000)),
            tp_working_type: None,
            sl_working_type: None,
            reduce_only: false,
        }
    }

    fn local_client(addr: std::net::SocketAddr, timeout: Duration) -> Client {
        Client::build(
            Environment::Simulation,
            format!("http://{addr}"),
            creds(),
            false,
            timeout,
        )
        .unwrap()
    }

    fn http_ok(extra_headers: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n{extra_headers}content-length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// Loopback server that records one request and answers with `response`
    /// (or never answers when `None`).
    async fn serve_once(
        response: Option<Vec<u8>>,
    ) -> (
        std::net::SocketAddr,
        tokio::sync::oneshot::Receiver<Vec<u8>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            // Read headers plus the declared body.
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).to_string();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let _ = tx.send(request);
            match response {
                Some(response) => {
                    let _ = socket.write_all(&response).await;
                }
                None => tokio::time::sleep(Duration::from_secs(30)).await,
            }
        });
        (addr, rx)
    }

    #[tokio::test]
    async fn place_order_sends_a_correctly_signed_request() {
        let (addr, request) = serve_once(Some(http_ok(
            "",
            r#"{"success":true,"orderId":"7023456789"}"#,
        )))
        .await;
        let client = local_client(addr, REQUEST_TIMEOUT);
        let ack = client.place_order(&order()).await.unwrap();
        assert_eq!(ack.order_id, 7_023_456_789);

        let raw = String::from_utf8(request.await.unwrap()).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(
            head.starts_with("POST /capi/v3/order HTTP/1.1\r\n"),
            "{head}"
        );
        let header = |name: &str| {
            head.lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
                })
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        assert_eq!(header("access-key"), "test-key");
        assert_eq!(header("access-passphrase"), "test-pass");
        assert_eq!(header("content-type"), "application/json");
        let timestamp: u64 = header("access-timestamp").parse().unwrap();
        assert_eq!(
            header("access-sign"),
            sign(
                b"test-secret",
                timestamp,
                Method::Post,
                "/capi/v3/order",
                "",
                body
            )
        );
        assert_eq!(body, serde_json::to_string(&order()).unwrap());
    }

    #[tokio::test]
    async fn leverage_must_be_confirmed_as_requested() {
        let symbol = Symbol::new("BTCUSDT").unwrap();
        let ack = |acked: &str, long: &str| {
            format!(
                r#"{{"symbol":"{acked}","marginType":"ISOLATED","crossLeverage":"0","isolatedLongLeverage":"{long}","isolatedShortLeverage":"5"}}"#
            )
        };
        let (addr, _request) = serve_once(Some(http_ok("", &ack("BTCUSDT", "5")))).await;
        let client = local_client(addr, REQUEST_TIMEOUT);
        client.set_isolated_leverage(&symbol, 5).await.unwrap();

        for wrong in [ack("BTCUSDT", "20"), ack("ETHUSDT", "5")] {
            let (addr, _request) = serve_once(Some(http_ok("", &wrong))).await;
            let client = local_client(addr, REQUEST_TIMEOUT);
            assert!(matches!(
                client.set_isolated_leverage(&symbol, 5).await,
                Err(WeexError::OutcomeUnknown(_))
            ));
        }
    }

    #[tokio::test]
    async fn margin_type_change_must_be_confirmed() {
        let symbol = Symbol::new("BTCUSDT").unwrap();
        let ok = r#"{"code":"200","msg":"success","requestTime":1764505776347}"#;
        let (addr, _request) = serve_once(Some(http_ok("", ok))).await;
        let client = local_client(addr, REQUEST_TIMEOUT);
        client.set_isolated_margin(&symbol).await.unwrap();

        let (addr, _request) = serve_once(Some(http_ok("", "{}"))).await;
        let client = local_client(addr, REQUEST_TIMEOUT);
        assert!(matches!(
            client.set_isolated_margin(&symbol).await,
            Err(WeexError::OutcomeUnknown(_))
        ));
    }

    #[tokio::test]
    async fn foreign_client_order_id_in_ack_is_outcome_unknown() {
        let body = r#"{"success":true,"orderId":"1","clientOrderId":"someone-else"}"#;
        let (addr, _request) = serve_once(Some(http_ok("", body))).await;
        let client = local_client(addr, REQUEST_TIMEOUT);
        assert!(matches!(
            client.place_order(&order()).await,
            Err(WeexError::OutcomeUnknown(_))
        ));
    }

    #[tokio::test]
    async fn unanswered_mutation_is_outcome_unknown_but_read_is_not() {
        let (addr, _request) = serve_once(None).await;
        let client = local_client(addr, Duration::from_millis(300));
        let error = client.place_order(&order()).await.unwrap_err();
        assert!(matches!(error, WeexError::OutcomeUnknown(_)), "{error:?}");
        assert!(!error.definitely_not_executed());

        let (addr, _request) = serve_once(None).await;
        let client = local_client(addr, Duration::from_millis(300));
        let error = client.balances().await.unwrap_err();
        assert!(matches!(error, WeexError::Http(_)), "{error:?}");
    }

    #[tokio::test]
    async fn refused_connection_is_definitely_not_executed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let client = local_client(addr, REQUEST_TIMEOUT);
        let error = client.place_order(&order()).await.unwrap_err();
        assert!(error.definitely_not_executed(), "{error:?}");
        let text = format!("{error} {error:?}");
        for leaked in ["test-key", "test-secret", "test-pass", "/capi/"] {
            assert!(!text.contains(leaked), "{text}");
        }
    }

    #[tokio::test]
    async fn invalid_requests_are_refused_before_sending() {
        // Port 9 is never contacted: validation fails first.
        let client = local_client("127.0.0.1:9".parse().unwrap(), REQUEST_TIMEOUT);
        let symbol = Symbol::new("BTCUSDT").unwrap();
        assert!(matches!(
            client.close_position(&symbol, 0).await,
            Err(WeexError::InvalidInput(_))
        ));
        assert!(matches!(
            client.set_isolated_leverage(&symbol, 0).await,
            Err(WeexError::InvalidInput(_))
        ));
        let mut bad = order();
        bad.quantity = Decimal::ZERO;
        assert!(matches!(
            client.place_order(&bad).await,
            Err(WeexError::InvalidInput(_))
        ));
    }

    #[test]
    fn client_debug_shows_no_credentials() {
        let client = Client::new(Environment::Simulation, creds()).unwrap();
        let text = format!("{client:?}");
        assert!(!text.contains("test-"), "{text}");
        assert_eq!(client.environment(), Environment::Simulation);
    }

    #[test]
    fn a_test_build_has_no_client_for_weex() {
        for environment in [Environment::Simulation, Environment::Production] {
            let client = Client::new(environment, creds()).unwrap();
            assert_eq!(client.base_url, "http://127.0.0.1:1");
        }
    }
}
