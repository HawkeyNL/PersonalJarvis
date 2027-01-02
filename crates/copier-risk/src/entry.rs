//! Entry evaluation: the checks of the broker in a fixed order, then the
//! orders for the chosen entry mode.

use jarvis_signal_template::{EntryPrice, Side as SignalSide};
use jarvis_weex::math::{
    client_order_id, floor_to_precision, ioc_limit_price, risk_quantity, round_stop, Entry,
    SizingInput, SymbolRules,
};
use jarvis_weex::{
    OrderRequest, OrderType, PlanType, PositionSide, Side, Symbol, TimeInForce, TpSlRequest,
    WorkingType,
};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

use crate::{
    distance_pct, is_venue, loss, pct_of, weekly_limit_reached, EntryMode, Mandate, Market, Reject,
    RiskState, Signal, Strategy, MAX_TP_LEVELS,
};

/// Liquidation must be at least this many times further away than the stop.
const LIQUIDATION_MARGIN: Decimal = Decimal::from_parts(125, 0, 0, false, 2);

/// How far a signal's post time may lie ahead of the broker's clock.
pub const MAX_CLOCK_SKEW_MS: u64 = 5_000;

/// What to send for an accepted entry signal.
#[derive(Debug, Clone)]
pub struct EntryPlan {
    pub symbol: Symbol,
    pub position_side: PositionSide,
    /// Set isolated margin and this leverage before any leg; send no leg if
    /// either fails.
    pub leverage: u32,
    /// The signal's stop-loss rounded toward the entry; every leg carries it
    /// with trigger type `CONTRACT_PRICE` (the last trade price, the price
    /// the loss bound is computed on), executed at market.
    pub stop_loss: Decimal,
    /// Entry orders, all LIMIT: IOC for immediate legs (the price is the
    /// slippage cap), GTC for resting limits.
    pub legs: Vec<OrderRequest>,
    /// Reduce-only partial take-profits for the full planned size, to place
    /// once filled. After partial fills, recompute them with
    /// [`take_profit_orders`] for the filled size.
    pub take_profits: Vec<TpSlRequest>,
    /// Worst-case loss budgeted to the legs, fees and stop slippage
    /// included. Count it as open risk while the trade is open or pending.
    pub risk: Decimal,
    /// Why the market leg of a market-and-limit signal was left out, if it
    /// was.
    pub dropped_market_leg: Option<Reject>,
}

/// One entry order before sizing.
#[derive(Debug, Clone, Copy)]
struct Leg {
    /// An IOC at the live price, capped by the mandate's slippage.
    immediate: bool,
    /// Live price for an immediate leg, limit price otherwise.
    level: Decimal,
    /// Share of the risk budget and of the available balance.
    share: Decimal,
    /// Leg name for the client order id.
    name: &'static str,
}

impl Leg {
    fn now(reference: Decimal, share: Decimal) -> Self {
        Self {
            immediate: true,
            level: reference,
            share,
            name: "market",
        }
    }

    fn limit(level: Decimal, share: Decimal, name: &'static str) -> Self {
        Self {
            immediate: false,
            level,
            share,
            name,
        }
    }
}

/// What every per-leg check needs.
struct Context<'a> {
    mandate: &'a Mandate,
    rules: &'a SymbolRules,
    side: Side,
    position_side: PositionSide,
    /// Stop-loss rounded toward the entry.
    sl: Decimal,
    tps: &'a [Decimal],
    /// Live price an immediate entry trades against: ask for a buy, bid for
    /// a sell.
    reference: Decimal,
}

impl Context<'_> {
    /// The stop is on the loss side of `from` and its distance is inside the
    /// mandate band.
    fn check_stop(&self, from: Decimal) -> Result<(), Reject> {
        let beyond = match self.position_side {
            PositionSide::Long => self.sl < from,
            PositionSide::Short => self.sl > from,
        };
        if !beyond {
            return Err(Reject::SlWrongSide);
        }
        let in_band = distance_pct(self.sl, from).is_some_and(|d| {
            d >= self.mandate.sl_min_distance_pct && d <= self.mandate.sl_max_distance_pct
        });
        if in_band {
            Ok(())
        } else {
            Err(Reject::SlDistance)
        }
    }

    /// The worst fill price of a leg once it passed its checks: the IOC cap
    /// of an immediate leg or the limit price on the price grid.
    fn leg_price(&self, leg: Leg) -> Result<Decimal, Reject> {
        let bps = if leg.immediate {
            self.mandate.slippage_bps
        } else {
            0
        };
        let price = ioc_limit_price(self.side, leg.level, bps, self.rules.price_precision)
            .ok_or(Reject::EntryDeviation)?;
        if !leg.immediate {
            // Distance from the market for limit entries: a level further
            // away than any allowed stop is a mis-scaled number.
            let near = distance_pct(price, self.reference)
                .is_some_and(|d| d <= self.mandate.sl_max_distance_pct);
            if !near {
                return Err(Reject::EntryDeviation);
            }
        }
        self.check_stop(price)?;
        // An immediate leg, or a limit at or through the live price, fills
        // near the live price, so the stop must also suit that price.
        let marketable = match self.side {
            Side::Buy => price >= self.reference,
            Side::Sell => price <= self.reference,
        };
        if leg.immediate || marketable {
            self.check_stop(self.reference)?;
        }
        // Against the triggers as they will be sent.
        let beyond_tp = self.tps.iter().any(|tp| {
            let trigger = round_tp(self.position_side, *tp, self.rules.price_precision);
            match self.side {
                Side::Buy => price >= trigger,
                Side::Sell => price <= trigger,
            }
        });
        if beyond_tp {
            return Err(Reject::EntryBeyondTp);
        }
        Ok(price)
    }
}

/// Runs the broker checks on an entry signal, in order, and plans its
/// orders. The first failing check is the reason:
///
/// 1. mandate valid, not halted, not expired, environment matches, equity
///    positive, weekly loss limit not reached (checked before the budgets
///    so a breach is not hidden behind them; the broker should also call
///    [`weekly_limit_reached`] after every realised loss), account state
///    usable;
/// 2. instrument allowed, symbol rules present, quote valid;
/// 3. stop-loss present, beyond the live price and inside the distance band
///    from it; at most [`MAX_TP_LEVELS`] take-profits, each positive and
///    within `tp_max_distance_pct` of it;
/// 4. signal age, and a post time at most [`MAX_CLOCK_SKEW_MS`] ahead; a
///    range with `0 < low < high`; live price within
///    `max_entry_deviation_bps` of the limit or of the zone; then the entry mode picks the legs and each leg's worst
///    fill must keep the stop on the right side and in band, stay short of
///    every take-profit, and a limit must lie within `sl_max_distance_pct`
///    of the live price;
/// 5. leverage (isolated): the highest that keeps liquidation behind the
///    budgeted stop fill, `floor(100 / (widest distance % × 1.25 +
///    maintenance margin %))`, where the distance runs from each leg's
///    worst fill to the stop moved `stop_slippage_bps` further away; capped
///    by the mandate and the symbol maximum. The
///    maintenance margin is the higher of the symbol's (when known) and the
///    mandate's; [`Reject::LiquidationBeforeSl`] when not even 1x is safe;
/// 6. size per leg with [`risk_quantity`] on the leg's share of the risk
///    budget and of the available balance, so the legs together never lose
///    more than the risk per trade, even when every leg fills at its worst
///    price and the stop fills `stop_slippage_bps` beyond its trigger;
/// 7. open trades below the limit, and no open or pending copied trade on
///    this instrument (any channel, either side);
/// 8. today's realised loss + open risk + this signal's risk within the
///    daily limit;
/// 9. trades today, cooldown after consecutive losses;
/// 10. the week's realised loss + open risk + this signal's risk within the
///     weekly limit.
///
/// The market leg of a [`EntryPrice::MarketAndLimit`] signal is checked
/// against the live price: when its fill could be beyond a take-profit or
/// its stop distance is out of band it is dropped instead of rejecting the
/// signal. In `split` mode the limit keeps its half of the budget; when the
/// market leg was the only leg, the limit takes the full budget.
pub fn evaluate_entry(
    mandate: &Mandate,
    state: &RiskState,
    signal: &Signal,
    market: &Market,
    now_ms: u64,
) -> Result<EntryPlan, Reject> {
    let intent = &signal.intent;

    // 1. Mandate and halt.
    if mandate.validate().is_err() {
        return Err(Reject::InvalidMandate);
    }
    if state.halted {
        return Err(Reject::Halted);
    }
    if now_ms >= mandate.expires_at_ms {
        return Err(Reject::Expired);
    }
    if !is_venue(mandate.environment, market.environment) {
        return Err(Reject::EnvironmentMismatch);
    }
    if state.equity <= Decimal::ZERO {
        return Err(Reject::InvalidState);
    }
    if weekly_limit_reached(mandate, state) {
        return Err(Reject::WeeklyLimit);
    }
    let open_risk = open_risk(state).ok_or(Reject::InvalidState)?;

    // 2. Instrument and market data.
    if !mandate.instruments.contains(&intent.instrument) {
        return Err(Reject::InstrumentNotAllowed);
    }
    let rules = market
        .rules
        .as_ref()
        .filter(|rules| rules.symbol.as_str() == intent.instrument)
        .ok_or(Reject::SymbolRulesMissing)?;
    let maintenance_ok = market
        .maintenance_margin_pct
        .is_none_or(|pct| pct >= Decimal::ZERO && pct < Decimal::ONE_HUNDRED);
    if !market.quote.is_valid(rules.price_precision)
        || market.taker_fee < Decimal::ZERO
        || !maintenance_ok
    {
        return Err(Reject::InvalidMarket);
    }
    let (side, position_side, reference) = match intent.side {
        SignalSide::Buy => (Side::Buy, PositionSide::Long, market.quote.ask),
        SignalSide::Sell => (Side::Sell, PositionSide::Short, market.quote.bid),
    };

    // 3. Stop-loss and take-profits against the live price.
    if intent.sl <= Decimal::ZERO {
        return Err(Reject::SlMissing);
    }
    let ctx = Context {
        mandate,
        rules,
        side,
        position_side,
        sl: round_stop(position_side, intent.sl, rules.price_precision),
        tps: &intent.tps,
        reference,
    };
    let market_and_limit = matches!(intent.entry, EntryPrice::MarketAndLimit(_));
    match ctx.check_stop(reference) {
        // The market leg of a market-and-limit signal is checked per leg
        // and dropped rather than rejected; a stop the price already passed
        // still rejects.
        Err(Reject::SlDistance) if market_and_limit => {}
        result => result?,
    }
    if intent.tps.len() > MAX_TP_LEVELS {
        return Err(Reject::TooManyTakeProfits);
    }
    for tp in &intent.tps {
        let near = *tp > Decimal::ZERO
            && distance_pct(*tp, reference).is_some_and(|d| d <= mandate.tp_max_distance_pct);
        if !near {
            return Err(Reject::TpDistance);
        }
    }

    // 4. Signal age, entry deviation, legs.
    if signal.posted_at_ms > now_ms.saturating_add(MAX_CLOCK_SKEW_MS) {
        return Err(Reject::SignalFromFuture);
    }
    if now_ms.saturating_sub(signal.posted_at_ms) > mandate.max_signal_age_ms {
        return Err(Reject::SignalTooOld);
    }
    if let EntryPrice::Range { low, high } = intent.entry {
        if low <= Decimal::ZERO || low >= high {
            return Err(Reject::InvalidLevels);
        }
    }
    let nearest_level = match intent.entry {
        // A market leg has no signal price; the limit of a market-and-limit
        // signal is bounded per leg.
        EntryPrice::Market | EntryPrice::MarketAndLimit(_) => None,
        EntryPrice::Limit(price) => Some(price),
        EntryPrice::Range { low, high } => Some(reference.max(low).min(high)),
    };
    if let Some(level) = nearest_level {
        let max_pct = Decimal::from(mandate.max_entry_deviation_bps) / Decimal::ONE_HUNDRED;
        let deviation_ok = distance_pct(reference, level).is_some_and(|d| d <= max_pct);
        if !deviation_ok {
            return Err(Reject::EntryDeviation);
        }
    }
    let mut planned: Vec<(Leg, Decimal)> = Vec::with_capacity(2);
    let mut dropped_market_leg = None;
    for leg in plan_legs(mandate.strategy.entry_mode, &intent.entry, side, reference) {
        match ctx.leg_price(leg) {
            Ok(price) => planned.push((leg, price)),
            Err(reason) if leg.immediate && market_and_limit => dropped_market_leg = Some(reason),
            Err(reason) => return Err(reason),
        }
    }
    if let (EntryPrice::MarketAndLimit(limit), true) = (&intent.entry, planned.is_empty()) {
        let leg = Leg::limit(*limit, Decimal::ONE, "limit");
        planned.push((leg, ctx.leg_price(leg)?));
    }

    // 5. Leverage, chosen so liquidation stays behind the slipped stop fill.
    let stop_slippage = Decimal::from(mandate.stop_slippage_bps) / Decimal::from(10_000);
    let slipped_exit = match position_side {
        PositionSide::Long => Decimal::ONE.checked_sub(stop_slippage),
        PositionSide::Short => Decimal::ONE.checked_add(stop_slippage),
    }
    .and_then(|factor| ctx.sl.checked_mul(factor))
    .ok_or(Reject::LiquidationBeforeSl)?;
    let cap = mandate.max_leverage.min(rules.max_leverage);
    if cap == 0 {
        return Err(Reject::Leverage);
    }
    let maintenance = market
        .maintenance_margin_pct
        .unwrap_or(Decimal::ZERO)
        .max(mandate.maintenance_margin_pct);
    let mut widest_stop = Decimal::ZERO;
    for (_, price) in &planned {
        let distance = distance_pct(slipped_exit, *price).ok_or(Reject::LiquidationBeforeSl)?;
        widest_stop = widest_stop.max(distance);
    }
    let leverage = liquidation_safe_leverage(widest_stop, maintenance, cap)
        .ok_or(Reject::LiquidationBeforeSl)?;

    // 6. Size.
    let budget = pct_of(state.equity, mandate.risk_per_trade_pct).ok_or(Reject::InvalidState)?;
    let mut sized: Vec<(Leg, Entry)> = Vec::with_capacity(planned.len());
    let mut risk = Decimal::ZERO;
    for (leg, price) in planned {
        let leg_budget = budget * leg.share;
        let balance = state.available_balance * leg.share;
        // The legs share the symbol's position cap.
        let mut leg_rules = rules.clone();
        leg_rules.max_position_size = rules.max_position_size.map(|max| max * leg.share);
        let input = SizingInput {
            side: position_side,
            reference_price: if leg.immediate { leg.level } else { price },
            slippage_bps: if leg.immediate {
                mandate.slippage_bps
            } else {
                0
            },
            stop_loss: ctx.sl,
            max_loss: leg_budget,
            taker_fee: market.taker_fee,
            stop_slippage,
            max_notional: balance
                .checked_mul(Decimal::from(leverage))
                .ok_or(Reject::InvalidState)?,
            available_balance: balance,
            leverage,
        };
        let entry = risk_quantity(&leg_rules, &input).ok_or(Reject::SizeBelowMin)?;
        risk += leg_budget;
        sized.push((leg, entry));
    }

    // 7. Open trades.
    if state.open_trades.len() >= mandate.max_open_positions as usize {
        return Err(Reject::OpenPositionsLimit);
    }
    // One copied trade per instrument over all channels and both sides:
    // WEEX may merge same-side orders into one position, and the isolated
    // leverage this plan sets applies to both sides of the symbol.
    if state
        .open_trades
        .iter()
        .any(|trade| trade.symbol == rules.symbol)
    {
        return Err(Reject::InstrumentAlreadyOpen);
    }

    // 8. Daily budget, open risk included.
    let within = |realized: Decimal, pct: Decimal| -> Result<bool, Reject> {
        let limit = pct_of(state.equity, pct).ok_or(Reject::InvalidState)?;
        let committed = loss(realized)
            .checked_add(open_risk)
            .and_then(|sum| sum.checked_add(risk))
            .ok_or(Reject::InvalidState)?;
        Ok(committed <= limit)
    };
    if !within(state.realized_pnl_today, mandate.daily_loss_pct)? {
        return Err(Reject::DailyBudget);
    }

    // 9. Trades per day and cooldown.
    if state.trades_today >= mandate.max_trades_per_day {
        return Err(Reject::TradesPerDay);
    }
    if state.consecutive_losses >= mandate.cooldown_after_losses {
        // Without a loss time the cooldown is treated as running.
        let running = state
            .last_loss_at_ms
            .is_none_or(|at| now_ms < at.saturating_add(mandate.cooldown_ms));
        if running {
            return Err(Reject::Cooldown);
        }
    }

    // 10. Weekly budget.
    if !within(state.realized_pnl_week, mandate.weekly_loss_pct)? {
        return Err(Reject::WeeklyBudget);
    }

    let legs = sized
        .iter()
        .map(|(leg, entry)| OrderRequest {
            symbol: rules.symbol.clone(),
            side,
            position_side,
            order_type: OrderType::Limit,
            time_in_force: Some(if leg.immediate {
                TimeInForce::Ioc
            } else {
                TimeInForce::Gtc
            }),
            quantity: entry.quantity,
            price: Some(entry.limit_price),
            new_client_order_id: client_order_id(&signal.key, leg.name),
            tp_trigger_price: None,
            sl_trigger_price: Some(ctx.sl),
            tp_working_type: None,
            sl_working_type: Some(WorkingType::ContractPrice),
            reduce_only: false,
        })
        .collect();
    let quantity = sized
        .iter()
        .try_fold(Decimal::ZERO, |sum, (_, entry)| {
            sum.checked_add(entry.quantity)
        })
        .ok_or(Reject::InvalidState)?;
    Ok(EntryPlan {
        symbol: rules.symbol.clone(),
        position_side,
        leverage,
        stop_loss: ctx.sl,
        legs,
        take_profits: take_profit_orders(
            &mandate.strategy,
            rules,
            position_side,
            &intent.tps,
            quantity,
            &signal.key,
        ),
        risk,
        dropped_market_leg,
    })
}

/// Sum of the open risk of all copied trades; `None` for an unusable state.
fn open_risk(state: &RiskState) -> Option<Decimal> {
    if state.equity <= Decimal::ZERO || state.available_balance < Decimal::ZERO {
        return None;
    }
    state
        .open_trades
        .iter()
        .try_fold(Decimal::ZERO, |sum, trade| {
            (trade.open_risk >= Decimal::ZERO)
                .then(|| sum.checked_add(trade.open_risk))
                .flatten()
        })
}

/// The legs an entry mode picks for the signal's entry levels.
fn plan_legs(mode: EntryMode, entry: &EntryPrice, side: Side, reference: Decimal) -> Vec<Leg> {
    let (one, half) = (Decimal::ONE, Decimal::new(5, 1));
    let buy = side == Side::Buy;
    match *entry {
        EntryPrice::Market => vec![Leg::now(reference, one)],
        EntryPrice::Limit(price) => vec![Leg::limit(price, one, "limit")],
        EntryPrice::Range { low, high } => {
            let better = if buy {
                Leg::limit(low, one, "low")
            } else {
                Leg::limit(high, one, "high")
            };
            match mode {
                EntryMode::Split => {
                    vec![Leg::limit(low, half, "low"), Leg::limit(high, half, "high")]
                }
                EntryMode::BestPrice => vec![better],
                EntryMode::MarketIfInside if low <= reference && reference <= high => {
                    vec![Leg::now(reference, one)]
                }
                // Outside the zone on the side the price comes from: the
                // level it reaches first.
                EntryMode::MarketIfInside if buy && reference > high => {
                    vec![Leg::limit(high, one, "high")]
                }
                EntryMode::MarketIfInside if !buy && reference < low => {
                    vec![Leg::limit(low, one, "low")]
                }
                // Already past the zone: the better level, which fills at
                // once; its stop is checked from the live price as well.
                EntryMode::MarketIfInside => vec![better],
            }
        }
        EntryPrice::MarketAndLimit(price) => {
            let limit_is_better = if buy {
                price < reference
            } else {
                price > reference
            };
            match mode {
                EntryMode::Split => {
                    vec![Leg::now(reference, half), Leg::limit(price, half, "limit")]
                }
                EntryMode::BestPrice if limit_is_better => vec![Leg::limit(price, one, "limit")],
                // The market level is the price at posting time, so the live
                // price counts as inside the zone.
                EntryMode::BestPrice | EntryMode::MarketIfInside => vec![Leg::now(reference, one)],
            }
        }
    }
}

/// Reduce-only take-profit orders for `quantity` of a position, split by the
/// strategy's allocation:
/// - allocation for levels the signal does not have goes to its last
///   take-profit; without take-profits the whole position is the runner;
/// - each quantity is rounded down to the quantity precision and capped at
///   the max order size; the rounding dust stays with the runner;
/// - a level whose quantity is below the minimum order is merged into the
///   next level, and after the last level into the runner.
///
/// Triggers are rounded toward the entry so a take-profit is never further
/// away than the signal's, and execute at market. Returns no orders when
/// the arithmetic overflows: the stop-loss still covers the position.
pub fn take_profit_orders(
    strategy: &Strategy,
    rules: &SymbolRules,
    side: PositionSide,
    tps: &[Decimal],
    quantity: Decimal,
    signal_key: &str,
) -> Vec<TpSlRequest> {
    let Some(last) = tps.len().checked_sub(1) else {
        return Vec::new();
    };
    let mut shares = vec![Decimal::ZERO; tps.len()];
    for (i, pct) in strategy.tp_allocation_pct.iter().enumerate() {
        let Some(share) = shares[i.min(last)].checked_add(*pct) else {
            return Vec::new();
        };
        shares[i.min(last)] = share;
    }
    let mut orders = Vec::with_capacity(tps.len());
    let mut carry = Decimal::ZERO;
    for (i, (tp, share)) in tps.iter().zip(shares).enumerate() {
        let Some(wanted) = quantity
            .checked_mul(share)
            .and_then(|part| carry.checked_add(part / Decimal::ONE_HUNDRED))
        else {
            return Vec::new();
        };
        let size = floor_to_precision(wanted, rules.quantity_precision).min(rules.max_order_size);
        if size <= Decimal::ZERO || size < rules.min_order_size {
            carry = wanted;
            continue;
        }
        carry = Decimal::ZERO;
        orders.push(TpSlRequest {
            symbol: rules.symbol.clone(),
            client_algo_id: client_order_id(signal_key, &format!("tp{}", i + 1)),
            plan_type: PlanType::TakeProfit,
            trigger_price: round_tp(side, *tp, rules.price_precision),
            execute_price: None,
            quantity: Some(size),
            position_side: side,
            trigger_price_type: Some(WorkingType::ContractPrice),
        });
    }
    orders
}

/// A take-profit trigger rounded to the price grid toward the entry.
fn round_tp(side: PositionSide, tp: Decimal, price_precision: u32) -> Decimal {
    let toward_entry = match side {
        PositionSide::Long => RoundingStrategy::ToNegativeInfinity,
        PositionSide::Short => RoundingStrategy::ToPositiveInfinity,
    };
    tp.round_dp_with_strategy(price_precision, toward_entry)
}

/// Highest isolated leverage whose liquidation lies at least
/// [`LIQUIDATION_MARGIN`] times further away than the stop fill. At leverage `L`
/// the position is liquidated after an adverse move of about
/// `100 / L − maintenance` percent, so
/// `L = floor(100 / (stop × 1.25 + maintenance))`, at most `cap`. `None`
/// below 1x.
fn liquidation_safe_leverage(stop_pct: Decimal, maintenance_pct: Decimal, cap: u32) -> Option<u32> {
    let needed = stop_pct
        .checked_mul(LIQUIDATION_MARGIN)?
        .checked_add(maintenance_pct)?;
    let leverage = Decimal::ONE_HUNDRED
        .checked_div(needed)?
        .floor()
        .min(Decimal::from(cap))
        .to_u32()?;
    (leverage >= 1).then_some(leverage)
}
