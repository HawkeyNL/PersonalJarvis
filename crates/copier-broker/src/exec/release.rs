//! End a stuck trade by hand, asked by root on this machine.
//!
//! It changes the ledger only and sends WEEX nothing but reads. The first
//! request shows what is known and gives a code; the same request with that
//! code ends the trade, when nothing changed in between. So WEEX is read
//! twice, [`Timing::release_gap`] apart.

use sha2::{Digest, Sha256};

use super::*;
use crate::{
    position_side, ReleaseProof, ReleaseRefusal, ReleaseReply, ReleaseRequest, ReleaseSeen,
};

/// What the code of an earlier answer stands for.
pub(super) struct Offer {
    code: String,
    shown: Vec<u8>,
    at_ms: u64,
}

/// What the request needs to know from outside the environment's desk.
pub struct Asked<'a> {
    pub store: &'a Mutex<Store>,
    pub desk: &'a Desk,
    pub client: Option<&'a Client>,
    /// The key files are there, whether they work or not.
    pub has_key_files: bool,
    /// An Open or follow-up for this trade may still be busy.
    pub running: bool,
}

impl Asked<'_> {
    pub async fn release(&self, request: &ReleaseRequest) -> Result<ReleaseReply, BrokerError> {
        let desk = self.desk;
        if desk.ledger_too_new {
            return Err(BrokerError::LedgerTooNew);
        }
        // No pass and no order sequence runs meanwhile.
        let _sequence = desk.sequence.lock().await;
        let key = signal_key(&request.strategy_id, &request.message_id);
        let mut found = desk.ledger().ledger().find(&key).cloned();
        if let Some(trade) = &mut found {
            // A pass between the two requests must not make the code invalid.
            (trade.read_at_ms, trade.stop_confirmed_at_ms) = (None, None);
        }
        let mut refusals = Vec::new();
        if request.environment != Environment::Simulation {
            refusals.push(ReleaseRefusal::SimulationOnly);
        }
        let halt = lock(self.store).env_mut(desk.environment).halt_state();
        if !halt.halted || !halt.persisted {
            refusals.push(ReleaseRefusal::NotHalted);
        }
        if self.running {
            refusals.push(ReleaseRefusal::RequestRunning);
        }

        let now = clock_ms();
        let mut trade = match (&found, &request.symbol, request.side) {
            (Some(trade), _, _) => trade.clone(),
            (None, Some(symbol), Some(side)) => CopiedTrade::never_known(request, symbol, side),
            (None, _, _) => return Err(BrokerError::UnknownTrade),
        };
        let named = request.symbol.as_ref();
        if named.is_some_and(|symbol| *symbol != trade.symbol) {
            refusals.push(ReleaseRefusal::OtherSymbol);
        }
        let symbol = Symbol::new(&trade.symbol).map_err(|_| BrokerError::InvalidRequest)?;
        if found.is_none() && desk.ledger().ledger().is_full() {
            return Err(BrokerError::StateUnavailable);
        }
        if found.is_some() && !trade.is_open() {
            refusals.push(ReleaseRefusal::AlreadyClosed);
        }

        let seen = match self.client {
            Some(client) => match look(client, &symbol).await {
                Ok(seen) => Some(seen),
                Err(error) => {
                    tracing::warn!(%error, "WEEX not readable for a release");
                    refusals.push(ReleaseRefusal::Unreadable);
                    None
                }
            },
            None => {
                if self.has_key_files {
                    refusals.push(ReleaseRefusal::KeyConfigured);
                }
                if !request.stated {
                    refusals.push(ReleaseRefusal::NotStated);
                }
                None
            }
        };
        if let Some(seen) = &seen {
            if !seen.positions.is_empty() {
                refusals.push(ReleaseRefusal::PositionOpen);
            }
            if !seen.orders.is_empty() || seen.conditional_orders > 0 {
                refusals.push(ReleaseRefusal::OrderOpen);
            }
            // Without the key nothing can become final any more.
            let long = millis(desk.timing.release_stuck);
            let stuck = |at| now.saturating_sub(at) >= long;
            if found.is_some() && !trade.unresolved_since().is_some_and(stuck) {
                refusals.push(ReleaseRefusal::NotStuck);
            }
        }

        let proof = match self.client {
            Some(_) => ReleaseProof::SeenOnWeex,
            None => ReleaseProof::OwnerStated,
        };
        let assumed_loss = found.as_ref().map(|trade| trade.risk);
        let mut reply = ReleaseReply {
            trade: found.as_ref().map(|trade| Box::new(trade.status())),
            symbol: trade.symbol.clone(),
            orders: trade.release_orders(),
            seen,
            proof,
            assumed_loss,
            refusals,
            code: None,
            released: false,
        };
        let shown = serde_json::to_vec(&(&found, &reply, request.stated, request.side))
            .map_err(|_| BrokerError::StateUnavailable)?;
        self.decide(request, shown, now, &mut reply);
        let released = reply.released;
        tracing::warn!(
            strategy = crate::mask(request.strategy_id.as_str()),
            message = crate::mask(request.message_id.as_str()),
            symbol = trade.symbol,
            phase = ?found.as_ref().map(|trade| trade.phase),
            ?proof,
            ?assumed_loss,
            refusals = ?reply.refusals,
            confirmed = released,
            "release of a copied trade asked"
        );
        if !released {
            return Ok(reply);
        }

        let known = match self.client {
            Some(client) if found.is_some() => {
                let trader = Trader {
                    store: self.store,
                    desk,
                    client,
                };
                let exits = trader.exits(&trade, &symbol).await;
                exits.map_or(Decimal::ZERO, |(_, pnl)| pnl)
            }
            _ => Decimal::ZERO,
        };
        trade.end_by_owner(known, proof);
        let written = desk.ledger().update(|ledger| {
            match ledger.trades.iter_mut().find(|t| t.key() == key) {
                Some(slot) => *slot = trade.clone(),
                None => ledger.trades.push(trade.clone()),
            }
        });
        tracing::warn!(
            strategy = crate::mask(request.strategy_id.as_str()),
            message = crate::mask(request.message_id.as_str()),
            result = ?trade.realized_pnl,
            saved = written.is_ok(),
            "copied trade ended by the owner"
        );
        // It holds in memory: the next write of the ledger has it too.
        written?;
        // Finishes a flatten that waited for this trade.
        desk.wake();
        reply.trade = Some(Box::new(trade.status()));
        Ok(reply)
    }

    /// Gives a code, or checks the one in the request against what is shown
    /// now. A refusal makes an earlier code void, except for a request that
    /// may be running.
    fn decide(&self, request: &ReleaseRequest, shown: Vec<u8>, now: u64, reply: &mut ReleaseReply) {
        let timing = self.desk.timing;
        let mut offer = self.desk.offer.lock().unwrap_or_else(|e| e.into_inner());
        if !reply.refusals.is_empty() {
            // A request that just happens to be read changes nothing yet, and
            // what it does change, the code no longer fits.
            if reply.refusals != [ReleaseRefusal::RequestRunning] {
                *offer = None;
            }
            return;
        }
        let Some(code) = &request.confirm else {
            let digest = Sha256::new()
                .chain_update(&shown)
                .chain_update(now.to_le_bytes());
            let code = hex::encode(&digest.finalize()[..4]);
            reply.code = Some(code.clone());
            *offer = Some(Offer {
                code,
                shown,
                at_ms: now,
            });
            return;
        };
        let age = offer
            .as_ref()
            .filter(|offer| offer.code == *code && offer.shown == shown)
            .map(|offer| now.saturating_sub(offer.at_ms))
            .filter(|age| *age <= millis(timing.release_valid));
        match age {
            None => reply.refusals.push(ReleaseRefusal::CodeNotValid),
            Some(age) if age < millis(timing.release_gap) => {
                reply.refusals.push(ReleaseRefusal::TooSoon)
            }
            Some(_) => {
                reply.released = true;
                *offer = None;
            }
        }
    }
}

/// Everything the account has on the symbol, whoever it belongs to.
async fn look(client: &Client, symbol: &Symbol) -> Result<ReleaseSeen, WeexError> {
    let positions = client.positions().await?;
    let of_symbol = |p: &&Position| p.symbol == symbol.as_str() && !p.size.is_zero();
    Ok(ReleaseSeen {
        positions: positions
            .iter()
            .filter(of_symbol)
            .map(|p| (position_side(p.side), p.size))
            .collect(),
        orders: client
            .open_orders(Some(symbol), 0)
            .await?
            .iter()
            .map(|order| order.order_id)
            .collect(),
        conditional_orders: client.open_algo_orders(Some(symbol), 1).await?.len(),
    })
}

impl Trader<'_> {
    /// Look now and then whether a trade the owner ended shows up after all:
    /// one of its orders, or a position no open trade explains. Then the
    /// strategy stops and the trade needs the owner again. New entries on
    /// the symbol are refused anyway while WEEX shows something there. When
    /// the orders cannot be read, a position still counts, and without one
    /// the trade keeps the issue it has.
    pub(super) async fn watch_released(&self) -> Result<(), WeexError> {
        let now = clock_ms();
        let last = self.desk.released_read_ms.load(Ordering::SeqCst);
        let trades = self.desk.ledger().ledger().trades.clone();
        let mut released = trades
            .iter()
            .filter(|t| t.ended_by_owner.is_some())
            .peekable();
        if released.peek().is_none() || now.saturating_sub(last) < millis(self.desk.timing.balance)
        {
            return Ok(());
        }
        self.desk.released_read_ms.store(now, Ordering::SeqCst);
        let positions = self.client.positions().await?;
        let mut failed = None;
        for trade in released {
            let used = trades
                .iter()
                .any(|t| t.is_open() && t.symbol == trade.symbol);
            let held = !used && OnSymbol::find(trade, &positions).count > 0;
            let known = trade.has_appeared();
            let appeared = if held {
                true
            } else if matches!(failed, Some(WeexError::RateLimited { .. })) {
                known
            } else {
                self.order_appeared(trade).await.unwrap_or_else(|error| {
                    failed = Some(error);
                    known
                })
            };
            if appeared == known {
                continue;
            }
            let mut trade = trade.clone();
            trade.issue = Some(if appeared {
                TradeIssue::AppearedAfterRelease
            } else {
                TradeIssue::OrderUnresolved
            });
            self.save(&trade);
            if appeared {
                tracing::error!("a trade the owner ended shows up on WEEX");
                self.auto_disable(&trade.strategy_id, AutoDisable::OrderUnresolved);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// An order of the trade works, or filled more than is known.
    async fn order_appeared(&self, trade: &CopiedTrade) -> Result<bool, WeexError> {
        let listed = self
            .list_orders(trade, &Symbol::new(&trade.symbol)?)
            .await?;
        Ok(trade.legs.iter().any(|leg| {
            let filled = |order: &Order| order.executed_qty > Some(leg.filled);
            listed.open.iter().any(|order| Listed::is(leg, order))
                || listed.find(leg).is_some_and(filled)
        }))
    }
}
