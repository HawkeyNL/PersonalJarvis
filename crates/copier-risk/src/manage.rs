//! Follow-ups and flattening: steps that only ever lower the risk of a
//! copied trade.

use jarvis_signal_template::Action;
use jarvis_weex::math::{floor_to_precision, round_stop, SymbolRules};
use jarvis_weex::{ClientOrderId, PositionSide, Symbol};
use rust_decimal::Decimal;

use crate::{Mandate, Quote, Reject, Trade, TrimSome};

/// A follow-up for one copied trade. Linking it to the right trade is the
/// caller's job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Followup {
    /// An action parsed from a channel message.
    Signal(Action),
    /// TP1 was reached, announced in the channel or filled on the exchange.
    Tp1Hit,
    /// "Trim some" without a percentage.
    TrimSome,
}

impl From<Action> for Followup {
    fn from(action: Action) -> Self {
        Self::Signal(action)
    }
}

/// One exchange operation for a copied trade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagementStep {
    /// Move a stop-loss of the position to `stop_loss`. One step per stop
    /// order of the trade. Modify `sl_order_id` in place; if it has to be
    /// replaced instead, cancel it only once the new stop is confirmed, so
    /// the position is never left without a stop. `None`: no stop order id is
    /// known, place a full-position stop.
    MoveSl {
        symbol: Symbol,
        position_id: u64,
        stop_loss: Decimal,
        sl_order_id: Option<u64>,
    },
    /// Reduce-only close of `quantity` of the position.
    ClosePartial {
        symbol: Symbol,
        position_id: u64,
        position_side: PositionSide,
        quantity: Decimal,
    },
    /// Close the whole position with `closePositions`, always naming both
    /// the symbol and the position id. If the close fails or its outcome is
    /// unknown, stop and reconcile: do not run the steps after it, which
    /// cancel the position's stop-loss and take-profit orders.
    Close { symbol: Symbol, position_id: u64 },
    /// Cancel an entry order that has not filled.
    CancelEntry {
        symbol: Symbol,
        client_order_id: ClientOrderId,
    },
    /// Cancel a conditional (stop-loss or take-profit) order left behind by
    /// a closed trade, so it cannot act on a later trade on the same symbol
    /// and side.
    CancelConditional { symbol: Symbol, order_id: u64 },
}

/// What a batch of follow-ups does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FollowupPlan {
    /// Exchange steps, in order.
    pub steps: Vec<ManagementStep>,
    /// Follow-ups that were refused or could not be carried out, with the
    /// reason; the caller should notify. They never block the others.
    pub skipped: Vec<(Followup, Reject)>,
}

/// Turns follow-ups for one trade into exchange steps, in order. Nothing
/// here adds risk, so follow-ups apply even when the copier is halted or the
/// mandate expired. A refused follow-up lands in [`FollowupPlan::skipped`]
/// and never blocks a risk-reducing one before or after it.
/// - `MoveSlToEntry`, `Tp1Hit` (when `tp1_moves_sl_to_entry`) and
///   `TrimSome` (when set to move the stop) move the stop to the entry
///   only if that lowers risk; otherwise they do nothing.
/// - `UpdateSl` must lower risk ([`Reject::RiskIncreasing`]).
/// - A new stop is rounded toward the entry and must stay short of the live
///   price ([`Reject::StopBeyondMarket`]).
/// - Every stop move first cancels the pending entries: they carry the old
///   stop and would add risk behind the tightened one.
/// - `ClosePartial(p)` closes `p` % of the remaining quantity rounded down.
///   A rounded quantity below the minimum order is skipped
///   ([`Reject::SizeBelowMin`]); one that reaches the whole position is
///   `CloseAll`.
/// - `CloseAll` cancels the pending entries, closes the position by id, then
///   cancels the trade's stop-loss and take-profit orders. Later follow-ups
///   in the batch are ignored.
/// - `Cancel` cancels pending entries only and never closes a position.
///
/// Stop moves and partial closes need a filled position; for a trade with
/// only pending entries they do nothing (a risk-increasing `UpdateSl` is
/// still refused). An error means the inputs are unusable and nothing may
/// be done.
pub fn evaluate_followup(
    mandate: &Mandate,
    trade: &Trade,
    followups: &[Followup],
    rules: &SymbolRules,
    quote: Quote,
) -> Result<FollowupPlan, Reject> {
    if rules.symbol != trade.symbol {
        return Err(Reject::SymbolRulesMissing);
    }
    if !quote.is_valid(rules.price_precision) {
        return Err(Reject::InvalidMarket);
    }
    if trade.entry <= Decimal::ZERO || trade.sl <= Decimal::ZERO || trade.quantity < Decimal::ZERO {
        return Err(Reject::InvalidState);
    }
    let strategy = &mandate.strategy;
    let mut plan = FollowupPlan::default();
    let mut sl = trade.sl;
    let mut quantity = trade.quantity;
    let mut cancelled = false;
    for followup in followups {
        let action = match *followup {
            Followup::Signal(action) => action,
            Followup::Tp1Hit if strategy.tp1_moves_sl_to_entry => Action::MoveSlToEntry,
            Followup::TrimSome if strategy.trim_some == TrimSome::MoveSlToEntry => {
                Action::MoveSlToEntry
            }
            Followup::Tp1Hit | Followup::TrimSome => continue,
        };
        let outcome = match action {
            Action::MoveSlToEntry => new_stop(trade, rules, quote, sl, trade.entry, false),
            Action::UpdateSl(target) => new_stop(trade, rules, quote, sl, target, true),
            Action::ClosePartial(percent) => {
                match partial_quantity(trade, rules, quantity, percent) {
                    Ok(Some(close)) if close >= quantity => {
                        close_all(trade, cancelled, &mut plan.steps);
                        return Ok(plan);
                    }
                    Ok(Some(close)) => {
                        if let Some(position_id) = trade.position_id {
                            plan.steps.push(ManagementStep::ClosePartial {
                                symbol: trade.symbol.clone(),
                                position_id,
                                position_side: trade.side,
                                quantity: close,
                            });
                            quantity -= close;
                        }
                        Ok(None)
                    }
                    Ok(None) => Ok(None),
                    Err(reason) => Err(reason),
                }
            }
            Action::CloseAll => {
                close_all(trade, cancelled, &mut plan.steps);
                return Ok(plan);
            }
            Action::Cancel => {
                if !cancelled {
                    cancel_entries(trade, &mut plan.steps);
                    cancelled = true;
                }
                Ok(None)
            }
        };
        match outcome {
            Ok(Some(new_sl)) => {
                let Some(position_id) = trade.position_id else {
                    continue;
                };
                if !cancelled {
                    cancel_entries(trade, &mut plan.steps);
                    cancelled = true;
                }
                let ids: Vec<Option<u64>> = if trade.sl_order_ids.is_empty() {
                    vec![None]
                } else {
                    trade.sl_order_ids.iter().copied().map(Some).collect()
                };
                plan.steps
                    .extend(ids.into_iter().map(|sl_order_id| ManagementStep::MoveSl {
                        symbol: trade.symbol.clone(),
                        position_id,
                        stop_loss: new_sl,
                        sl_order_id,
                    }));
                sl = new_sl;
            }
            Ok(None) => {}
            Err(reason) => plan.skipped.push((*followup, reason)),
        }
    }
    Ok(plan)
}

/// The stop to move to, `None` when the move would not lower risk (an
/// error for an explicit `UpdateSl`) or the trade has no position.
fn new_stop(
    trade: &Trade,
    rules: &SymbolRules,
    quote: Quote,
    current: Decimal,
    target: Decimal,
    explicit: bool,
) -> Result<Option<Decimal>, Reject> {
    if target <= Decimal::ZERO {
        return Err(Reject::InvalidFollowup);
    }
    let new_sl = round_stop(trade.side, target, rules.price_precision);
    let reduces = match trade.side {
        PositionSide::Long => new_sl > current,
        PositionSide::Short => new_sl < current,
    };
    if !reduces {
        return if explicit && new_sl != current {
            Err(Reject::RiskIncreasing)
        } else {
            Ok(None)
        };
    }
    if trade.position_id.is_none() {
        return Ok(None);
    }
    let short_of_market = match trade.side {
        PositionSide::Long => new_sl < quote.bid,
        PositionSide::Short => new_sl > quote.ask,
    };
    if short_of_market {
        Ok(Some(new_sl))
    } else {
        Err(Reject::StopBeyondMarket)
    }
}

/// Quantity a partial close sends, rounded down; `None` without a position.
fn partial_quantity(
    trade: &Trade,
    rules: &SymbolRules,
    quantity: Decimal,
    percent: Decimal,
) -> Result<Option<Decimal>, Reject> {
    if percent <= Decimal::ZERO || percent > Decimal::ONE_HUNDRED {
        return Err(Reject::InvalidFollowup);
    }
    if trade.position_id.is_none() || quantity <= Decimal::ZERO {
        return Ok(None);
    }
    let wanted = quantity.checked_mul(percent).ok_or(Reject::InvalidState)? / Decimal::ONE_HUNDRED;
    let close = floor_to_precision(wanted, rules.quantity_precision);
    if close < quantity && (close <= Decimal::ZERO || close < rules.min_order_size) {
        return Err(Reject::SizeBelowMin);
    }
    Ok(Some(close))
}

/// Halt with flatten: for every copied trade, cancel its pending entries,
/// close its position by id and cancel its conditional orders. Never an
/// account-wide close.
pub fn flatten(trades: &[Trade]) -> Vec<ManagementStep> {
    let mut steps = Vec::new();
    for trade in trades {
        close_all(trade, false, &mut steps);
    }
    steps
}

/// Entries first so nothing reopens, then the close, then the conditional
/// orders: cancelling the stop before the close is confirmed would leave
/// the position unprotected.
fn close_all(trade: &Trade, cancelled: bool, steps: &mut Vec<ManagementStep>) {
    if !cancelled {
        cancel_entries(trade, steps);
    }
    if let Some(position_id) = trade.position_id {
        steps.push(ManagementStep::Close {
            symbol: trade.symbol.clone(),
            position_id,
        });
    }
    steps.extend(
        trade
            .sl_order_ids
            .iter()
            .chain(&trade.tp_order_ids)
            .map(|&order_id| ManagementStep::CancelConditional {
                symbol: trade.symbol.clone(),
                order_id,
            }),
    );
}

fn cancel_entries(trade: &Trade, steps: &mut Vec<ManagementStep>) {
    steps.extend(
        trade
            .pending_entries
            .iter()
            .map(|id| ManagementStep::CancelEntry {
                symbol: trade.symbol.clone(),
                client_order_id: id.clone(),
            }),
    );
}
