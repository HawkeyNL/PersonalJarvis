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
    /// Move the position's stop-loss order to `stop_loss`.
    MoveSl {
        symbol: Symbol,
        position_id: u64,
        stop_loss: Decimal,
    },
    /// Reduce-only close of `quantity` of the position.
    ClosePartial {
        symbol: Symbol,
        position_id: u64,
        position_side: PositionSide,
        quantity: Decimal,
    },
    /// Close the whole position with `closePositions`, always naming both
    /// the symbol and the position id.
    Close { symbol: Symbol, position_id: u64 },
    /// Cancel an entry order that has not filled.
    CancelEntry {
        symbol: Symbol,
        client_order_id: ClientOrderId,
    },
}

/// Turns follow-ups for one trade into exchange steps, in order. Nothing
/// here adds risk, so follow-ups apply even when the copier is halted or the
/// mandate expired:
/// - `MoveSlToEntry`, `Tp1Hit` (when `tp1_moves_sl_to_entry`) and
///   `TrimSome` (when set to move the stop) move the stop to the entry
///   only if that lowers risk and the live price has not passed the entry;
///   otherwise they do nothing.
/// - `UpdateSl` must lower risk, or the whole batch is rejected with
///   [`Reject::RiskIncreasing`]. The new stop is rounded toward the entry
///   and must stay short of the live price ([`Reject::StopBeyondMarket`]).
/// - Every stop move first cancels the pending entries: they carry the old
///   stop and would add risk behind the tightened one.
/// - `ClosePartial(p)` closes `p` % of the remaining quantity rounded down.
///   A rounded quantity below the minimum order is skipped (the caller
///   should notify); one that reaches the whole position is `CloseAll`.
/// - `CloseAll` cancels the pending entries and closes the position by id.
/// - `Cancel` cancels pending entries only and never closes a position.
///
/// Stop moves and partial closes need a filled position; for a trade with
/// only pending entries they do nothing (a risk-increasing `UpdateSl` is
/// still rejected).
pub fn evaluate_followup(
    mandate: &Mandate,
    trade: &Trade,
    followups: &[Followup],
    rules: &SymbolRules,
    quote: Quote,
) -> Result<Vec<ManagementStep>, Reject> {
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
    let mut steps = Vec::new();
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
        match action {
            Action::MoveSlToEntry | Action::UpdateSl(_) => {
                let (target, must_reduce) = match action {
                    Action::UpdateSl(target) if target <= Decimal::ZERO => {
                        return Err(Reject::InvalidFollowup)
                    }
                    Action::UpdateSl(target) => (target, true),
                    _ => (trade.entry, false),
                };
                let new_sl = round_stop(trade.side, target, rules.price_precision);
                let reduces = match trade.side {
                    PositionSide::Long => new_sl > sl,
                    PositionSide::Short => new_sl < sl,
                };
                if !reduces {
                    if must_reduce && new_sl != sl {
                        return Err(Reject::RiskIncreasing);
                    }
                    continue;
                }
                let Some(position_id) = trade.position_id else {
                    continue;
                };
                let short_of_market = match trade.side {
                    PositionSide::Long => new_sl < quote.bid,
                    PositionSide::Short => new_sl > quote.ask,
                };
                if !short_of_market {
                    // A move to the entry the price already passed is
                    // skipped so it cannot block a close in the same batch.
                    if must_reduce {
                        return Err(Reject::StopBeyondMarket);
                    }
                    continue;
                }
                // A pending entry carries the old stop and would add risk
                // behind the tightened one.
                if !cancelled {
                    cancel_entries(trade, &mut steps);
                    cancelled = true;
                }
                steps.push(ManagementStep::MoveSl {
                    symbol: trade.symbol.clone(),
                    position_id,
                    stop_loss: new_sl,
                });
                sl = new_sl;
            }
            Action::ClosePartial(percent) => {
                if percent <= Decimal::ZERO || percent > Decimal::ONE_HUNDRED {
                    return Err(Reject::InvalidFollowup);
                }
                let Some(position_id) = trade.position_id.filter(|_| quantity > Decimal::ZERO)
                else {
                    continue;
                };
                let wanted = quantity.checked_mul(percent).ok_or(Reject::InvalidState)?
                    / Decimal::ONE_HUNDRED;
                let close = floor_to_precision(wanted, rules.quantity_precision);
                if close >= quantity {
                    close_all(trade, cancelled, &mut steps);
                    return Ok(steps);
                }
                if close <= Decimal::ZERO || close < rules.min_order_size {
                    continue;
                }
                steps.push(ManagementStep::ClosePartial {
                    symbol: trade.symbol.clone(),
                    position_id,
                    position_side: trade.side,
                    quantity: close,
                });
                quantity -= close;
            }
            Action::CloseAll => {
                close_all(trade, cancelled, &mut steps);
                return Ok(steps);
            }
            Action::Cancel => {
                if !cancelled {
                    cancel_entries(trade, &mut steps);
                    cancelled = true;
                }
            }
        }
    }
    Ok(steps)
}

/// Halt with flatten: for every copied trade, cancel its pending entries
/// and close its position by id. Never an account-wide close.
pub fn flatten(trades: &[Trade]) -> Vec<ManagementStep> {
    let mut steps = Vec::new();
    for trade in trades {
        close_all(trade, false, &mut steps);
    }
    steps
}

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
