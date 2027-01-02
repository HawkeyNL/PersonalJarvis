//! Request and response types. Requests are validated before they are sent;
//! responses ignore unknown fields and accept numbers as JSON numbers or
//! numeric strings, since WEEX uses both.

use std::fmt;
use std::str::FromStr;

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::{plain, WeexError};

/// Contract symbol such as `BTCUSDT`: 1-32 uppercase ASCII letters or digits
/// (WEEX symbols are case-sensitive and uppercase). Safe to put in a query.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct Symbol(String);

impl Symbol {
    pub fn new(symbol: &str) -> Result<Self, WeexError> {
        if symbol.is_empty()
            || symbol.len() > 32
            || !symbol
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Err(WeexError::InvalidInput(
                "symbol must be 1-32 uppercase ASCII letters or digits",
            ));
        }
        Ok(Self(symbol.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `newClientOrderId` / `clientAlgoId`: 1-36 characters of `[A-Za-z0-9.:/_-]`.
/// None of these characters is percent-encoded in a URL query.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct ClientOrderId(String);

impl ClientOrderId {
    pub const MAX_LEN: usize = 36;

    pub fn new(id: &str) -> Result<Self, WeexError> {
        if id.is_empty()
            || id.len() > Self::MAX_LEN
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".:/_-".contains(&b))
        {
            return Err(WeexError::InvalidInput(
                "client order id must be 1-36 characters of [A-Za-z0-9.:/_-]",
            ));
        }
        Ok(Self(id.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ClientOrderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PositionSide {
    Long,
    Short,
}

/// Entry order types. Conditional types are only placed via [`TpSlRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderType {
    Limit,
    Market,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TimeInForce {
    Gtc,
    Ioc,
    Fok,
    PostOnly,
}

/// Trigger price source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum WorkingType {
    ContractPrice,
    MarkPrice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlanType {
    TakeProfit,
    StopLoss,
}

/// Order status as reported by WEEX; unknown values are kept as `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderStatus {
    New,
    Pending,
    Untriggered,
    Unactivated,
    PartiallyFilled,
    Filled,
    Canceled,
    Canceling,
    #[serde(other)]
    Other,
}

impl OrderStatus {
    /// The order can still fill.
    pub fn is_working(self) -> bool {
        !matches!(self, Self::Filled | Self::Canceled | Self::Other)
    }
}

fn ser_decimal<S: Serializer>(value: &Decimal, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&plain(value))
}

fn ser_opt_decimal<S: Serializer>(value: &Option<Decimal>, s: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => ser_decimal(value, s),
        None => s.serialize_none(),
    }
}

fn positive(value: Decimal, error: &'static str) -> Result<(), WeexError> {
    if value > Decimal::ZERO {
        Ok(())
    } else {
        Err(WeexError::InvalidInput(error))
    }
}

/// `POST /capi/v3/order`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderRequest {
    pub symbol: Symbol,
    pub side: Side,
    pub position_side: PositionSide,
    #[serde(rename = "type")]
    pub order_type: OrderType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<TimeInForce>,
    #[serde(serialize_with = "ser_decimal")]
    pub quantity: Decimal,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_opt_decimal"
    )]
    pub price: Option<Decimal>,
    pub new_client_order_id: ClientOrderId,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_opt_decimal"
    )]
    pub tp_trigger_price: Option<Decimal>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_opt_decimal"
    )]
    pub sl_trigger_price: Option<Decimal>,
    // WEEX spells these two with a capital first letter.
    #[serde(rename = "TpWorkingType", skip_serializing_if = "Option::is_none")]
    pub tp_working_type: Option<WorkingType>,
    #[serde(rename = "SlWorkingType", skip_serializing_if = "Option::is_none")]
    pub sl_working_type: Option<WorkingType>,
    pub reduce_only: bool,
}

impl OrderRequest {
    pub(crate) fn validate(&self) -> Result<(), WeexError> {
        positive(self.quantity, "quantity must be positive")?;
        match self.order_type {
            OrderType::Limit => {
                positive(
                    self.price.unwrap_or_default(),
                    "limit order needs a positive price",
                )?;
                if self.time_in_force.is_none() {
                    return Err(WeexError::InvalidInput("limit order needs timeInForce"));
                }
            }
            OrderType::Market => {
                if self.price.is_some() || self.time_in_force.is_some() {
                    return Err(WeexError::InvalidInput(
                        "market order takes no price or timeInForce",
                    ));
                }
            }
        }
        for price in [self.tp_trigger_price, self.sl_trigger_price]
            .into_iter()
            .flatten()
        {
            positive(price, "TP/SL trigger price must be positive")?;
        }
        if let Some(price) = self.price {
            // Long: sl < price < tp. Short: tp < price < sl.
            let (below, above) = match self.position_side {
                PositionSide::Long => (self.sl_trigger_price, self.tp_trigger_price),
                PositionSide::Short => (self.tp_trigger_price, self.sl_trigger_price),
            };
            if below.is_some_and(|below| below >= price)
                || above.is_some_and(|above| above <= price)
            {
                return Err(WeexError::InvalidInput(
                    "TP/SL trigger is on the wrong side of the limit price",
                ));
            }
        }
        Ok(())
    }
}

/// `POST /capi/v3/placeTpSlOrder`. `execute_price: None` executes at market;
/// `quantity: None` covers the full position (market execution only).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TpSlRequest {
    pub symbol: Symbol,
    pub client_algo_id: ClientOrderId,
    pub plan_type: PlanType,
    #[serde(serialize_with = "ser_decimal")]
    pub trigger_price: Decimal,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_opt_decimal"
    )]
    pub execute_price: Option<Decimal>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_opt_decimal"
    )]
    pub quantity: Option<Decimal>,
    pub position_side: PositionSide,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price_type: Option<WorkingType>,
}

impl TpSlRequest {
    pub(crate) fn validate(&self) -> Result<(), WeexError> {
        positive(self.trigger_price, "trigger price must be positive")?;
        if let Some(quantity) = self.quantity {
            positive(quantity, "TP/SL quantity must be positive or omitted")?;
        }
        if let Some(price) = self.execute_price {
            positive(price, "execute price must be positive or omitted")?;
            if self.quantity.is_none() {
                return Err(WeexError::InvalidInput(
                    "full-position TP/SL only supports market execution",
                ));
            }
        }
        Ok(())
    }
}

/// `POST /capi/v3/modifyTpSlOrder`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModifyTpSlRequest {
    pub order_id: u64,
    #[serde(serialize_with = "ser_decimal")]
    pub trigger_price: Decimal,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "ser_opt_decimal"
    )]
    pub execute_price: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price_type: Option<WorkingType>,
}

impl ModifyTpSlRequest {
    pub(crate) fn validate(&self) -> Result<(), WeexError> {
        positive(self.trigger_price, "trigger price must be positive")?;
        if let Some(price) = self.execute_price {
            positive(price, "execute price must be positive or omitted")?;
        }
        Ok(())
    }
}

/// Which regular order to cancel.
#[derive(Debug, Clone)]
pub enum CancelTarget {
    OrderId(u64),
    ClientOrderId(ClientOrderId),
}

/// `POST /capi/v3/closePositions` body. Both fields are mandatory: without
/// them WEEX closes every position of the symbol or of the whole account.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClosePositionRequest<'a> {
    pub symbol: &'a Symbol,
    pub position_id: u64,
}

/// `POST /capi/v3/account/leverage` body for isolated margin.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IsolatedLeverageRequest<'a> {
    pub symbol: &'a Symbol,
    pub margin_type: &'static str,
    pub isolated_long_leverage: String,
    pub isolated_short_leverage: String,
}

/// `POST /capi/v3/account/marginType` body; only ISOLATED is ever sent.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MarginTypeRequest<'a> {
    pub symbol: &'a Symbol,
    pub margin_type: &'static str,
}

// ---- response helpers ----

fn decimal_from_value(value: &Value) -> Option<Decimal> {
    let text = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_owned(),
        _ => return None,
    };
    Decimal::from_str(&text)
        .or_else(|_| Decimal::from_scientific(&text))
        .ok()
}

fn de_decimal<'de, D: Deserializer<'de>>(d: D) -> Result<Decimal, D::Error> {
    decimal_from_value(&Value::deserialize(d)?)
        .ok_or_else(|| serde::de::Error::custom("invalid decimal"))
}

/// Missing, null or empty string becomes `None`; anything else must parse.
fn de_opt_decimal<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Decimal>, D::Error> {
    match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(value) => decimal_from_value(&value)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("invalid decimal")),
    }
}

fn id_from_value(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Ids come as JSON numbers or numeric strings depending on the endpoint.
fn de_id<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    id_from_value(&Value::deserialize(d)?).ok_or_else(|| serde::de::Error::custom("invalid id"))
}

/// Missing, null, 0 or empty becomes `None`.
fn de_opt_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(Option::<Value>::deserialize(d)?
        .as_ref()
        .and_then(id_from_value)
        .filter(|id| *id != 0))
}

fn de_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text,
        Some(other) => other.to_string(),
    })
}

// ---- responses ----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerTime {
    pub server_time: u64,
}

/// Contracts are parsed one by one, so an odd one does not hide the others.
#[derive(Debug, Clone, Deserialize)]
#[serde(from = "RawExchangeInfo")]
pub struct ExchangeInfo {
    pub symbols: Vec<SymbolInfo>,
    /// Names, cut to 32 characters, of contracts that could not be read.
    pub unreadable: Vec<String>,
}

#[derive(Deserialize)]
struct RawExchangeInfo {
    #[serde(default)]
    symbols: Vec<Value>,
}

impl From<RawExchangeInfo> for ExchangeInfo {
    fn from(raw: RawExchangeInfo) -> Self {
        let (mut symbols, mut unreadable) = (Vec::new(), Vec::new());
        for value in raw.symbols {
            match SymbolInfo::deserialize(&value) {
                Ok(info) => symbols.push(info),
                Err(_) => {
                    let name = value["symbol"].as_str().unwrap_or("?");
                    unreadable.push(name.chars().take(32).collect());
                }
            }
        }
        Self {
            symbols,
            unreadable,
        }
    }
}

/// Raw contract configuration; see [`crate::math::SymbolRules`] for the
/// validated form.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolInfo {
    pub symbol: String,
    #[serde(default)]
    pub margin_asset: String,
    #[serde(default)]
    pub contract_type: String,
    pub price_precision: u32,
    pub quantity_precision: u32,
    pub max_leverage: u32,
    #[serde(deserialize_with = "de_decimal")]
    pub taker_fee_rate: Decimal,
    /// API-specific taker fee; WEEX may omit it.
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub api_taker_fee_rate: Option<Decimal>,
    #[serde(deserialize_with = "de_decimal")]
    pub min_order_size: Decimal,
    #[serde(deserialize_with = "de_decimal")]
    pub max_order_size: Decimal,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub max_position_size: Option<Decimal>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookTicker {
    pub symbol: String,
    #[serde(deserialize_with = "de_decimal")]
    pub bid_price: Decimal,
    #[serde(deserialize_with = "de_decimal")]
    pub bid_qty: Decimal,
    #[serde(deserialize_with = "de_decimal")]
    pub ask_price: Decimal,
    #[serde(deserialize_with = "de_decimal")]
    pub ask_qty: Decimal,
    #[serde(default)]
    pub time: u64,
}

/// Position tiers of one contract, lowest first.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RiskLimits {
    pub symbol: String,
    pub brackets: Vec<RiskBracket>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RiskBracket {
    /// Position value in USDT where it starts and ends.
    #[serde(deserialize_with = "de_decimal")]
    pub notional_floor: Decimal,
    #[serde(deserialize_with = "de_decimal")]
    pub notional_cap: Decimal,
    /// As a fraction: 0.0015 is 0.15 %.
    #[serde(deserialize_with = "de_decimal")]
    pub maint_margin_ratio: Decimal,
}

impl RiskLimits {
    /// The brackets start at zero and follow each other, and every ratio is a
    /// fraction. A list with a gap could miss the one that counts.
    pub fn is_complete(&self) -> bool {
        let mut from = Decimal::ZERO;
        !self.brackets.is_empty()
            && self.brackets.iter().all(|bracket| {
                let follows = bracket.notional_floor == from && bracket.notional_cap > from;
                from = bracket.notional_cap;
                let ratio = bracket.maint_margin_ratio;
                follows && ratio > Decimal::ZERO && ratio < Decimal::ONE
            })
    }

    /// The highest maintenance margin, in percent, of any position worth up
    /// to `notional`.
    pub fn maintenance_pct(&self, notional: Decimal) -> Option<Decimal> {
        let reached = |bracket: &&RiskBracket| bracket.notional_floor <= notional;
        let brackets = self.brackets.iter().filter(reached);
        let ratio = brackets.map(|bracket| bracket.maint_margin_ratio).max()?;
        Some(ratio.checked_mul(Decimal::ONE_HUNDRED)?.normalize())
    }
}

/// The docs show arrays even for a single symbol; accept either form.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum OneOrMany<T> {
    Many(Vec<T>),
    One(T),
}

impl<T> OneOrMany<T> {
    pub fn into_vec(self) -> Vec<T> {
        match self {
            Self::Many(items) => items,
            Self::One(item) => vec![item],
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Balance {
    pub asset: String,
    #[serde(deserialize_with = "de_decimal")]
    pub balance: Decimal,
    #[serde(deserialize_with = "de_decimal")]
    pub available_balance: Decimal,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub frozen: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub unrealize_pnl: Option<Decimal>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    #[serde(deserialize_with = "de_id")]
    pub id: u64,
    pub symbol: String,
    pub side: PositionSide,
    #[serde(default)]
    pub margin_type: String,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub leverage: Option<Decimal>,
    #[serde(deserialize_with = "de_decimal")]
    pub size: Decimal,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub open_value: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub isolated_margin: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub unrealize_pnl: Option<Decimal>,
    /// `0` means no liquidation price at the moment.
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub liquidate_price: Option<Decimal>,
    #[serde(default)]
    pub updated_time: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    #[serde(deserialize_with = "de_id")]
    pub order_id: u64,
    #[serde(default, deserialize_with = "de_string")]
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
    pub position_side: PositionSide,
    pub status: OrderStatus,
    #[serde(rename = "type", default)]
    pub order_type: String,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub price: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub orig_qty: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub executed_qty: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub avg_price: Option<Decimal>,
    #[serde(default)]
    pub reduce_only: bool,
    #[serde(default)]
    pub time: u64,
    #[serde(default)]
    pub update_time: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlgoOrder {
    #[serde(deserialize_with = "de_id")]
    pub algo_id: u64,
    #[serde(default, deserialize_with = "de_string")]
    pub client_algo_id: String,
    #[serde(default)]
    pub order_type: String,
    pub symbol: String,
    pub side: Side,
    pub position_side: PositionSide,
    pub algo_status: OrderStatus,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub quantity: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub trigger_price: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub price: Option<Decimal>,
    #[serde(default)]
    pub close_position: bool,
    #[serde(default)]
    pub reduce_only: bool,
    #[serde(default, deserialize_with = "de_opt_id")]
    pub actual_order_id: Option<u64>,
}

/// Acknowledgement of an accepted place/cancel/TP-SL request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderAck {
    pub order_id: u64,
}

/// Acknowledgement of a position close: the market order WEEX created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseAck {
    pub position_id: u64,
    pub order_id: Option<u64>,
}

/// Margin mode and leverage of one symbol, as read back or as reported
/// after a leverage update.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolConfig {
    pub symbol: String,
    #[serde(default)]
    pub margin_type: String,
    #[serde(default)]
    pub separated_type: String,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub isolated_long_leverage: Option<Decimal>,
    #[serde(default, deserialize_with = "de_opt_decimal")]
    pub isolated_short_leverage: Option<Decimal>,
}

/// Raw `{success, orderId, errorCode, errorMessage}` shape shared by the
/// order, TP/SL and cancel endpoints, and `{positionId, successOrderId}` of
/// close.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawAck {
    pub success: bool,
    #[serde(default, deserialize_with = "de_opt_id")]
    pub order_id: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_id")]
    pub position_id: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_id")]
    pub success_order_id: Option<u64>,
    #[serde(default, alias = "origClientOrderId", deserialize_with = "de_string")]
    pub client_order_id: String,
    #[serde(default, deserialize_with = "de_string")]
    pub error_code: String,
    #[serde(default, deserialize_with = "de_string")]
    pub error_message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    fn order() -> OrderRequest {
        OrderRequest {
            symbol: Symbol::new("BTCUSDT").unwrap(),
            side: Side::Buy,
            position_side: PositionSide::Long,
            order_type: OrderType::Limit,
            time_in_force: Some(TimeInForce::Ioc),
            quantity: d("0.0100"),
            price: Some(d("69000.0")),
            new_client_order_id: ClientOrderId::new("jc0001").unwrap(),
            tp_trigger_price: None,
            sl_trigger_price: Some(d("68000")),
            tp_working_type: None,
            sl_working_type: Some(WorkingType::MarkPrice),
            reduce_only: false,
        }
    }

    #[test]
    fn order_serialises_in_the_documented_shape() {
        let json = serde_json::to_string(&order()).unwrap();
        assert_eq!(
            json,
            r#"{"symbol":"BTCUSDT","side":"BUY","positionSide":"LONG","type":"LIMIT","timeInForce":"IOC","quantity":"0.01","price":"69000","newClientOrderId":"jc0001","slTriggerPrice":"68000","SlWorkingType":"MARK_PRICE","reduceOnly":false}"#
        );
        order().validate().unwrap();
    }

    #[test]
    fn invalid_orders_are_refused_locally() {
        let mut o = order();
        o.quantity = Decimal::ZERO;
        assert!(o.validate().is_err());
        let mut o = order();
        o.price = None;
        assert!(o.validate().is_err());
        let mut o = order();
        o.time_in_force = None;
        assert!(o.validate().is_err());
        let mut o = order();
        o.order_type = OrderType::Market;
        assert!(o.validate().is_err(), "market with price");
        o.price = None;
        o.time_in_force = None;
        o.validate().unwrap();
        o.sl_trigger_price = Some(d("-1"));
        assert!(o.validate().is_err());
    }

    #[test]
    fn limit_order_brackets_must_surround_the_price() {
        let with = |side: PositionSide, sl: &str, tp: Option<&str>| {
            let mut o = order();
            o.position_side = side;
            o.side = if side == PositionSide::Long {
                Side::Buy
            } else {
                Side::Sell
            };
            o.sl_trigger_price = Some(d(sl));
            o.tp_trigger_price = tp.map(d);
            o.validate()
        };
        // Price is 69000.
        with(PositionSide::Long, "68000", Some("70000")).unwrap();
        with(PositionSide::Long, "68000", None).unwrap();
        with(PositionSide::Short, "70000", Some("68000")).unwrap();
        for (side, sl, tp) in [
            (PositionSide::Long, "69000", None),
            (PositionSide::Long, "70000", None),
            (PositionSide::Long, "68000", Some("69000")),
            (PositionSide::Long, "68000", Some("67000")),
            (PositionSide::Short, "68000", None),
            (PositionSide::Short, "70000", Some("71000")),
        ] {
            assert!(with(side, sl, tp).is_err(), "{side:?} {sl} {tp:?}");
        }
    }

    #[test]
    fn tp_sl_rules_follow_the_docs() {
        let mut r = TpSlRequest {
            symbol: Symbol::new("ETHUSDT").unwrap(),
            client_algo_id: ClientOrderId::new("jc-sl").unwrap(),
            plan_type: PlanType::StopLoss,
            trigger_price: d("2000"),
            execute_price: None,
            quantity: None,
            position_side: PositionSide::Long,
            trigger_price_type: Some(WorkingType::ContractPrice),
        };
        r.validate().unwrap();
        assert_eq!(
            serde_json::to_string(&r).unwrap(),
            r#"{"symbol":"ETHUSDT","clientAlgoId":"jc-sl","planType":"STOP_LOSS","triggerPrice":"2000","positionSide":"LONG","triggerPriceType":"CONTRACT_PRICE"}"#
        );
        r.execute_price = Some(d("1990"));
        assert!(
            r.validate().is_err(),
            "full position needs market execution"
        );
        r.quantity = Some(d("0.5"));
        r.validate().unwrap();
        r.quantity = Some(Decimal::ZERO);
        assert!(r.validate().is_err());
    }

    #[test]
    fn close_position_always_names_symbol_and_position() {
        let symbol = Symbol::new("BTCUSDT").unwrap();
        let body = serde_json::to_value(ClosePositionRequest {
            symbol: &symbol,
            position_id: 689_987_235_755_328_154,
        })
        .unwrap();
        assert_eq!(body["symbol"], "BTCUSDT");
        assert_eq!(body["positionId"], 689_987_235_755_328_154_u64);
        assert_eq!(body.as_object().unwrap().len(), 2);
    }

    #[test]
    fn symbols_and_client_ids_are_validated() {
        assert!(Symbol::new("btcusdt").is_err());
        assert!(Symbol::new("BTC&USDT").is_err());
        assert!(Symbol::new("").is_err());
        Symbol::new("1000PEPEUSDT").unwrap();
        ClientOrderId::new("a.b:c/d_e-F9").unwrap();
        assert!(ClientOrderId::new(&"a".repeat(37)).is_err());
        assert!(ClientOrderId::new("a b").is_err());
        assert!(ClientOrderId::new("a&b=c").is_err());
        assert!(ClientOrderId::new("").is_err());
    }

    #[test]
    fn documented_response_examples_parse() {
        let info: ExchangeInfo = serde_json::from_str(
            r#"{"assets":[],"rateLimits":[{"rateLimitType":"ORDERS","interval":"SECOND","intervalNum":10,"limit":5}],
            "symbols":[{"symbol":"BTCUSDT","marginAsset":"USDT","contractType":"PERPETUAL","pricePrecision":1,
            "quantityPrecision":6,"contractVal":0.000001,"maxLeverage":408,"takerFeeRate":0.001,
            "apiTakerFeeRate":0.0008,"minOrderSize":0.0001,"maxOrderSize":10000,"maxPositionSize":20000000,
            "marketOpenLimitSize":12000,"buyLimitPriceRatio":0.016,"sellLimitPriceRatio":0.015}]}"#,
        )
        .unwrap();
        let s = &info.symbols[0];
        assert_eq!(s.min_order_size, d("0.0001"));
        assert_eq!(s.api_taker_fee_rate, Some(d("0.0008")));
        assert_eq!(s.max_position_size, Some(d("20000000")));

        let orders: Vec<Order> = serde_json::from_str(
            r#"[{"avgPrice":"0","clientOrderId":"open-1","executedQty":"0","orderId":702345678901234600,
            "origQty":"0.02","price":"69500","reduceOnly":false,"side":"SELL","positionSide":"SHORT",
            "status":"NEW","symbol":"BTCUSDT","type":"LIMIT","time":1764505800000,"updateTime":1764505800000}]"#,
        )
        .unwrap();
        assert_eq!(orders[0].order_id, 702_345_678_901_234_600);
        assert_eq!(orders[0].status, OrderStatus::New);
        for (text, status) in [
            (r#""PARTIALLY_FILLED""#, OrderStatus::PartiallyFilled),
            (r#""EXPIRED""#, OrderStatus::Other),
        ] {
            assert_eq!(serde_json::from_str::<OrderStatus>(text).unwrap(), status);
        }

        let positions: Vec<Position> = serde_json::from_str(
            r#"[{"id":689987235755328154,"symbol":"BTCUSDT","side":"LONG","marginType":"CROSSED",
            "leverage":"100","size":"0.020000","liquidatePrice":"0","unrealizePnl":"-85.5690000"}]"#,
        )
        .unwrap();
        assert_eq!(positions[0].size, d("0.02"));

        let ack: RawAck = serde_json::from_str(
            r#"{"orderId":"702345678901234567","clientOrderId":"my-order-0001","success":true,"errorCode":"","errorMessage":""}"#,
        )
        .unwrap();
        assert_eq!(ack.order_id, Some(702_345_678_901_234_567));

        let tickers: OneOrMany<BookTicker> = serde_json::from_str(
            r#"[{"symbol":"BTCUSDT","bidPrice":"69350.1","bidQty":"12.5","askPrice":"69351.0","askQty":"8.3","time":1}]"#,
        )
        .unwrap();
        assert_eq!(tickers.into_vec()[0].ask_price, d("69351"));
    }

    #[test]
    fn malformed_numbers_are_errors_not_zero() {
        let bad = r#"[{"asset":"USDT","balance":"abc","availableBalance":"1"}]"#;
        assert!(serde_json::from_str::<Vec<Balance>>(bad).is_err());
        let bad = r#"[{"asset":"USDT","balance":"1","availableBalance":"1","frozen":"x"}]"#;
        assert!(serde_json::from_str::<Vec<Balance>>(bad).is_err());
    }
}
