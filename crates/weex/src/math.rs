//! Pure order math: symbol rules, rounding, risk-based sizing, capped entry
//! prices and deterministic client order ids. No I/O. All arithmetic is
//! checked: any overflow or invalid input yields `None`/an error, never a
//! panic or a silently wrong size.

use rust_decimal::{Decimal, RoundingStrategy};
use sha2::{Digest, Sha256};

use crate::{ClientOrderId, PositionSide, Side, Symbol, SymbolInfo, WeexError};

/// Precision WEEX reports beyond this is treated as malformed.
const MAX_PRECISION: u32 = 18;

/// Validated trading rules of one USDT-margined perpetual contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolRules {
    pub symbol: Symbol,
    /// Decimal places allowed in a price.
    pub price_precision: u32,
    /// Decimal places allowed in a quantity (base asset).
    pub quantity_precision: u32,
    pub min_order_size: Decimal,
    pub max_order_size: Decimal,
    /// Caps a single order only; the caller checks the total position.
    pub max_position_size: Option<Decimal>,
    pub max_leverage: u32,
    /// The API taker fee when WEEX reports one, else the general taker fee.
    pub taker_fee: Decimal,
}

impl TryFrom<&SymbolInfo> for SymbolRules {
    type Error = WeexError;

    fn try_from(info: &SymbolInfo) -> Result<Self, WeexError> {
        let invalid = WeexError::InvalidInput;
        if info.margin_asset != "USDT" || info.contract_type != "PERPETUAL" {
            return Err(invalid(
                "only USDT-margined perpetual contracts are supported",
            ));
        }
        if info.price_precision > MAX_PRECISION || info.quantity_precision > MAX_PRECISION {
            return Err(invalid("symbol precision out of range"));
        }
        if info.min_order_size <= Decimal::ZERO || info.max_order_size < info.min_order_size {
            return Err(invalid("symbol order size limits are inconsistent"));
        }
        if info
            .max_position_size
            .is_some_and(|max| max < info.min_order_size)
        {
            return Err(invalid("symbol position limit is below the minimum order"));
        }
        if info.max_leverage == 0 {
            return Err(invalid("symbol max leverage is zero"));
        }
        let taker_fee = info.api_taker_fee_rate.unwrap_or(info.taker_fee_rate);
        // A fee of 1 % or more per side is not a real perpetual fee schedule.
        if taker_fee < Decimal::ZERO || taker_fee >= Decimal::new(1, 2) {
            return Err(invalid("symbol taker fee out of range"));
        }
        Ok(Self {
            symbol: Symbol::new(&info.symbol)?,
            price_precision: info.price_precision,
            quantity_precision: info.quantity_precision,
            min_order_size: info.min_order_size,
            max_order_size: info.max_order_size,
            max_position_size: info.max_position_size,
            max_leverage: info.max_leverage,
            taker_fee,
        })
    }
}

/// Round down (toward negative infinity) to `decimals` places.
pub fn floor_to_precision(value: Decimal, decimals: u32) -> Decimal {
    value.round_dp_with_strategy(decimals, RoundingStrategy::ToNegativeInfinity)
}

/// Round a stop-loss to the price precision toward the entry (long rounds
/// up, short rounds down), so the rounded stop is never further away than
/// the signal's. Size with the rounded stop and send that same value.
pub fn round_stop(side: PositionSide, stop_loss: Decimal, price_precision: u32) -> Decimal {
    let strategy = match side {
        PositionSide::Long => RoundingStrategy::ToPositiveInfinity,
        PositionSide::Short => RoundingStrategy::ToNegativeInfinity,
    };
    stop_loss.round_dp_with_strategy(price_precision, strategy)
}

/// Inputs for [`risk_quantity`]. Fractions are plain ratios (`0.001` = 0.1 %).
#[derive(Debug, Clone)]
pub struct SizingInput {
    pub side: PositionSide,
    /// Book price the entry is placed against, at the price precision.
    pub reference_price: Decimal,
    /// Entry slippage cap in basis points; the IOC limit price is derived
    /// from it with [`ioc_limit_price`].
    pub slippage_bps: u32,
    /// Stop-loss already rounded with [`round_stop`].
    pub stop_loss: Decimal,
    /// Maximum loss in USDT if the stop-loss fills, fees and slippage included.
    pub max_loss: Decimal,
    /// Account taker fee per side; the symbol fee is used if it is higher.
    pub taker_fee: Decimal,
    /// Adverse slippage to budget for when the stop-loss fills, as a fraction
    /// of the stop price.
    pub stop_slippage: Decimal,
    /// Maximum position notional in USDT.
    pub max_notional: Decimal,
    /// Available USDT balance for margin and the opening fee.
    pub available_balance: Decimal,
    pub leverage: u32,
}

/// A sized IOC entry: send exactly this quantity at this limit price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub quantity: Decimal,
    pub limit_price: Decimal,
}

/// Risk-based entry. The worst entry fill is the IOC limit price `entry`
/// (see [`ioc_limit_price`]); with `fee` the higher of `input.taker_fee` and
/// the symbol taker fee and `b` the stop slippage, the worst loss per unit is
///
/// `|entry − sl| + sl × b + fee × (entry + sl × (1 + b))`
///
/// and `qty = max_loss / that`, capped by `max_notional / entry`, the
/// symbol's max order size, its max position size (this order alone: the
/// caller must check the total position) and what the available balance can
/// margin at `leverage` (margin plus opening fee), then floored to the
/// quantity precision.
///
/// `None` when the quantity is below the minimum order size or the input is
/// invalid: non-positive prices or limits, a stop-loss on the wrong side of
/// the entry or not rounded with [`round_stop`], a leverage of zero or above
/// the symbol maximum, an unusable slippage, or overflow.
pub fn risk_quantity(rules: &SymbolRules, input: &SizingInput) -> Option<Entry> {
    let zero = Decimal::ZERO;
    let stop = input.stop_loss;
    if stop <= zero
        || round_stop(input.side, stop, rules.price_precision) != stop
        || input.max_loss <= zero
        || input.max_notional <= zero
        || input.available_balance <= zero
        || input.taker_fee < zero
        || input.stop_slippage < zero
        || input.leverage == 0
        || input.leverage > rules.max_leverage
    {
        return None;
    }
    let entry_side = match input.side {
        PositionSide::Long => Side::Buy,
        PositionSide::Short => Side::Sell,
    };
    let entry = ioc_limit_price(
        entry_side,
        input.reference_price,
        input.slippage_bps,
        rules.price_precision,
    )?;
    let stop_ok = match input.side {
        PositionSide::Long => stop < input.reference_price.min(entry),
        PositionSide::Short => stop > input.reference_price.max(entry),
    };
    if !stop_ok {
        return None;
    }
    let fee = input.taker_fee.max(rules.taker_fee);
    let stop_slip = stop.checked_mul(input.stop_slippage)?;
    let exit_price = stop.checked_add(stop_slip)?;
    let fees = fee.checked_mul(entry.checked_add(exit_price)?)?;
    let per_unit_loss = (entry - stop)
        .abs()
        .checked_add(stop_slip)?
        .checked_add(fees)?;
    let by_risk = input.max_loss.checked_div(per_unit_loss)?;
    let by_notional = input.max_notional.checked_div(entry)?;
    let margin_ratio = Decimal::ONE
        .checked_div(Decimal::from(input.leverage))?
        .checked_add(fee)?;
    let by_balance = input
        .available_balance
        .checked_div(entry.checked_mul(margin_ratio)?)?;

    let mut quantity = by_risk
        .min(by_notional)
        .min(by_balance)
        .min(rules.max_order_size);
    if let Some(max_position) = rules.max_position_size {
        quantity = quantity.min(max_position);
    }
    let quantity = floor_to_precision(quantity, rules.quantity_precision);
    (quantity > zero && quantity >= rules.min_order_size).then_some(Entry {
        quantity,
        limit_price: entry,
    })
}

/// Limit price for an immediate-or-cancel entry that stands in for a market
/// order with a slippage cap: `ref × (1 + bps/10 000)` for a buy and
/// `ref × (1 − bps/10 000)` for a sell, rounded to the price precision toward
/// the reference so the cap is never exceeded (buy rounds down, sell up).
/// Pass a book price that is already at the price precision: then the result
/// never lands on the wrong side of the reference.
///
/// `None` for a non-positive reference, `slippage_bps >= 10 000`, a
/// non-positive result or overflow.
pub fn ioc_limit_price(
    side: Side,
    reference: Decimal,
    slippage_bps: u32,
    price_precision: u32,
) -> Option<Decimal> {
    if reference <= Decimal::ZERO || slippage_bps >= 10_000 {
        return None;
    }
    let offset = Decimal::from(slippage_bps).checked_div(Decimal::from(10_000))?;
    let (factor, strategy) = match side {
        Side::Buy => (
            Decimal::ONE.checked_add(offset)?,
            RoundingStrategy::ToNegativeInfinity,
        ),
        Side::Sell => (
            Decimal::ONE.checked_sub(offset)?,
            RoundingStrategy::ToPositiveInfinity,
        ),
    };
    let price = reference
        .checked_mul(factor)?
        .round_dp_with_strategy(price_precision, strategy);
    (price > Decimal::ZERO).then_some(price)
}

/// Deterministic client order id for one leg of one signal: `"jc"` followed
/// by the first 34 lowercase hex characters of SHA-256 over the
/// length-prefixed signal key and the leg name. The same signal and leg
/// always give the same id, so a resent order is recognisable.
pub fn client_order_id(signal_key: &str, leg: &str) -> ClientOrderId {
    let mut hasher = Sha256::new();
    // Length prefix: ("a|b", "c") and ("a", "b|c") must not collide.
    hasher.update((signal_key.len() as u64).to_be_bytes());
    hasher.update(signal_key.as_bytes());
    hasher.update(leg.as_bytes());
    let digest = hex::encode(hasher.finalize());
    let id = format!("jc{}", &digest[..ClientOrderId::MAX_LEN - 2]);
    ClientOrderId::new(&id).expect("hex digest is a valid client order id")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn d(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    fn info() -> SymbolInfo {
        serde_json::from_value(serde_json::json!({
            "symbol": "BTCUSDT", "marginAsset": "USDT", "contractType": "PERPETUAL",
            "pricePrecision": 1, "quantityPrecision": 4, "maxLeverage": 100,
            "takerFeeRate": "0.001", "apiTakerFeeRate": "0.0008",
            "minOrderSize": "0.0001", "maxOrderSize": "100", "maxPositionSize": "1000"
        }))
        .unwrap()
    }

    fn rules() -> SymbolRules {
        SymbolRules::try_from(&info()).unwrap()
    }

    fn sizing() -> SizingInput {
        SizingInput {
            side: PositionSide::Long,
            reference_price: d("50000"),
            slippage_bps: 30,
            stop_loss: d("49000"),
            max_loss: d("10"),
            taker_fee: d("0.0008"),
            stop_slippage: d("0.0005"),
            max_notional: d("100000"),
            available_balance: d("100000"),
            leverage: 5,
        }
    }

    #[test]
    fn rules_parse_and_prefer_the_api_fee() {
        let r = rules();
        assert_eq!(r.symbol.as_str(), "BTCUSDT");
        assert_eq!(r.taker_fee, d("0.0008"));
        assert_eq!(r.quantity_precision, 4);
        let mut i = info();
        i.api_taker_fee_rate = None;
        assert_eq!(SymbolRules::try_from(&i).unwrap().taker_fee, d("0.001"));
    }

    #[test]
    fn inconsistent_rules_are_refused() {
        let cases: [fn(&mut SymbolInfo); 8] = [
            |i| i.margin_asset = "USDC".into(),
            |i| i.contract_type = "TRADIFI_PERPETUAL".into(),
            |i| i.quantity_precision = 19,
            |i| i.min_order_size = Decimal::ZERO,
            |i| i.max_order_size = d("0.00001"),
            |i| i.max_leverage = 0,
            |i| i.api_taker_fee_rate = Some(d("0.01")),
            |i| i.symbol = "btc-usdt".into(),
        ];
        for mutate in cases {
            let mut i = info();
            mutate(&mut i);
            assert!(SymbolRules::try_from(&i).is_err(), "{i:?}");
        }
    }

    #[test]
    fn floor_rounds_down() {
        assert_eq!(floor_to_precision(d("1.23456"), 3), d("1.234"));
        assert_eq!(floor_to_precision(d("1.2349999"), 3), d("1.234"));
        assert_eq!(floor_to_precision(d("1.2"), 3), d("1.2"));
        assert_eq!(floor_to_precision(d("123.9"), 0), d("123"));
        assert_eq!(floor_to_precision(d("-1.25"), 1), d("-1.3"));
    }

    fn quantity(rules: &SymbolRules, input: &SizingInput) -> Option<Decimal> {
        risk_quantity(rules, input).map(|entry| entry.quantity)
    }

    #[test]
    fn risk_quantity_sizes_from_the_worst_entry_fill() {
        // Entry cap 50000 × 1.003 = 50150. Per unit: 1150 + 24.5 (stop slip)
        // + 0.0008 × (50150 + 49024.5) = 1253.8396; 10 / 1253.8396 = 0.00797…
        assert_eq!(
            risk_quantity(&rules(), &sizing()),
            Some(Entry {
                quantity: d("0.0079"),
                limit_price: d("50150"),
            })
        );
        // Short: cap 49850; 1150 + 25.5 + 0.0008 × (49850 + 51025.5) = 1256.2004.
        let mut s = sizing();
        s.side = PositionSide::Short;
        s.stop_loss = d("51000");
        assert_eq!(
            risk_quantity(&rules(), &s),
            Some(Entry {
                quantity: d("0.0079"),
                limit_price: d("49850"),
            })
        );
    }

    #[test]
    fn worst_case_loss_never_exceeds_the_budget() {
        for (side, reference, stop, loss, precision) in [
            (PositionSide::Long, "50000", "49000", "10", 1),
            (PositionSide::Long, "0.01230", "0.01190", "3", 5),
            (PositionSide::Long, "2500.5", "2400", "7.5", 1),
            (PositionSide::Short, "50000", "52500", "10", 1),
            (PositionSide::Short, "0.01190", "0.01230", "0.001", 5),
        ] {
            let mut r = rules();
            r.price_precision = precision;
            let mut s = sizing();
            s.side = side;
            s.reference_price = d(reference);
            s.stop_loss = d(stop);
            s.max_loss = d(loss);
            // The symbol fee wins when it is higher than the account fee.
            s.taker_fee = d("0.0001");
            let entry = risk_quantity(&r, &s).unwrap();
            let entry_side = match side {
                PositionSide::Long => Side::Buy,
                PositionSide::Short => Side::Sell,
            };
            assert_eq!(
                Some(entry.limit_price),
                ioc_limit_price(entry_side, d(reference), s.slippage_bps, precision)
            );
            // Fill at the IOC cap, stop fills with full slippage, both fees.
            let fee = r.taker_fee;
            let (fill, stop) = (entry.limit_price, d(stop));
            let per_unit = match side {
                PositionSide::Long => {
                    let exit = stop * (Decimal::ONE - s.stop_slippage);
                    fill - exit + fee * (fill + exit)
                }
                PositionSide::Short => {
                    let exit = stop * (Decimal::ONE + s.stop_slippage);
                    exit - fill + fee * (fill + exit)
                }
            };
            let worst = entry.quantity * per_unit;
            assert!(worst <= d(loss), "{side:?} {reference} {entry:?} {worst}");
        }
    }

    #[test]
    fn risk_quantity_respects_every_cap() {
        let mut s = sizing();
        s.max_loss = d("1000000");
        // Notional cap at the worst fill: 1000 / 50150 = 0.01994…
        s.max_notional = d("1000");
        assert_eq!(quantity(&rules(), &s), Some(d("0.0199")));
        // Balance cap: 100 / (50150 × (0.2 + 0.0008)) = 0.00993…
        s.max_notional = d("1000000");
        s.available_balance = d("100");
        assert_eq!(quantity(&rules(), &s), Some(d("0.0099")));
        // Max order size.
        s.available_balance = d("1000000000");
        s.max_notional = d("1000000000");
        let mut r = rules();
        r.max_order_size = d("0.5");
        assert_eq!(quantity(&r, &s), Some(d("0.5")));
        // Max position size.
        r.max_order_size = d("100");
        r.max_position_size = Some(d("0.25"));
        assert_eq!(quantity(&r, &s), Some(d("0.25")));
    }

    #[test]
    fn risk_quantity_below_minimum_or_invalid_is_none() {
        let mut s = sizing();
        s.max_loss = d("0.01");
        assert_eq!(risk_quantity(&rules(), &s), None, "below min order");
        let bad: [fn(&mut SizingInput); 12] = [
            |s| s.stop_loss = d("51000"),
            |s| s.stop_loss = d("50000"),
            |s| s.stop_loss = d("49000.05"),
            |s| s.reference_price = Decimal::ZERO,
            |s| s.slippage_bps = 10_000,
            |s| s.max_loss = d("-1"),
            |s| s.max_notional = Decimal::ZERO,
            |s| s.available_balance = Decimal::ZERO,
            |s| s.leverage = 0,
            |s| s.leverage = 101,
            |s| s.taker_fee = d("-0.001"),
            |s| s.stop_slippage = d("-0.001"),
        ];
        for mutate in bad {
            let mut s = sizing();
            mutate(&mut s);
            assert_eq!(risk_quantity(&rules(), &s), None, "{s:?}");
        }
        // Short stop between the entry cap and the reference.
        let mut s = sizing();
        s.side = PositionSide::Short;
        s.stop_loss = d("49900");
        assert_eq!(risk_quantity(&rules(), &s), None);
        let mut s = sizing();
        s.reference_price = Decimal::MAX;
        s.stop_loss = d("1");
        assert_eq!(risk_quantity(&rules(), &s), None, "overflow");
    }

    #[test]
    fn stops_round_toward_the_entry() {
        assert_eq!(
            round_stop(PositionSide::Long, d("49000.04"), 1),
            d("49000.1")
        );
        assert_eq!(
            round_stop(PositionSide::Short, d("51000.06"), 1),
            d("51000.0")
        );
        assert_eq!(
            round_stop(PositionSide::Long, d("49000.1"), 1),
            d("49000.1")
        );
        assert_eq!(
            round_stop(PositionSide::Short, d("0.012349"), 5),
            d("0.01234")
        );
    }

    #[test]
    fn ioc_price_rounds_toward_the_reference() {
        // 100.05 × 1.003 = 100.35015 → buy rounds down to 100.35.
        assert_eq!(
            ioc_limit_price(Side::Buy, d("100.05"), 30, 2),
            Some(d("100.35"))
        );
        // 100.05 × 0.997 = 99.74985 → sell rounds up to 99.75.
        assert_eq!(
            ioc_limit_price(Side::Sell, d("100.05"), 30, 2),
            Some(d("99.75"))
        );
        assert_eq!(
            ioc_limit_price(Side::Buy, d("50000"), 0, 1),
            Some(d("50000"))
        );
        for (side, reference, bps) in [
            (Side::Buy, "50000", 50),
            (Side::Sell, "50000", 50),
            (Side::Buy, "0.012345", 25),
            (Side::Sell, "0.012345", 25),
        ] {
            let reference = d(reference);
            let price = ioc_limit_price(side, reference, bps, 4).unwrap();
            let cap = Decimal::from(bps) / Decimal::from(10_000);
            match side {
                Side::Buy => assert!(price <= reference * (Decimal::ONE + cap)),
                Side::Sell => assert!(price >= reference * (Decimal::ONE - cap)),
            }
        }
    }

    #[test]
    fn ioc_price_refuses_nonsense() {
        assert_eq!(ioc_limit_price(Side::Sell, d("100"), 10_000, 2), None);
        assert_eq!(ioc_limit_price(Side::Buy, Decimal::ZERO, 10, 2), None);
        assert_eq!(ioc_limit_price(Side::Buy, Decimal::MAX, 10, 2), None);
        // A buy rounds down and can reach zero.
        assert_eq!(ioc_limit_price(Side::Buy, d("0.001"), 10, 2), None);
    }

    #[test]
    fn client_order_ids_are_stable_valid_and_distinct() {
        let a = client_order_id("chan:42/msg:1001", "entry");
        assert_eq!(a, client_order_id("chan:42/msg:1001", "entry"));
        assert_eq!(a.as_str().len(), 36);
        assert!(a.as_str().starts_with("jc"));
        assert!(a.as_str()[2..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert_ne!(a, client_order_id("chan:42/msg:1001", "sl"));
        assert_ne!(
            client_order_id("a|b", "c"),
            client_order_id("a", "b|c"),
            "no separator ambiguity"
        );
        // Arbitrary (even non-ASCII) keys still give a valid id.
        client_order_id("\u{1F680} signal", "");
    }
}
