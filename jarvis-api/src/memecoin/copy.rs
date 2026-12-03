//! Copy trading in the PAPER trader: paper copies of followed wallets.
//!
//! The [`follower`] polls the followed and probation wallets (reads only)
//! and queues their swaps for the paper task, the ledger's only writer.
//! Once a day [`score`] rescores the wallets and moves them along
//! candidate, probation, followed and dropped. Code decides all of it;
//! nothing here is an order.

pub mod follower;
pub mod score;
pub mod store;

use std::collections::HashSet;
use std::sync::Mutex;

use jarvis_market_data::swaps::{self as swaps, Quote, SwapEvent};
use jarvis_onchain::copy::{self as onchain_copy, Side};
use jarvis_store::Database;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use time::OffsetDateTime;

use self::store::{Outcome, Signal, SkipReason};
use super::bounded;

/// The copy strategy. Claude cannot create another one.
pub const COPY_STRATEGY_ID: &str = "copy-leaders";
/// Swaps waiting for the paper task, in the queue and once received.
pub const SIGNAL_QUEUE: usize = 64;
/// USDC has 6 decimals, SOL 9.
const USDC_DECIMALS: u8 = 6;
const SOL_DECIMALS: u8 = 9;

/// One swap of a polled wallet, as the follower saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaderSwap {
    pub wallet: String,
    /// The wallet was on probation when polled: quoted, never traded.
    pub probation: bool,
    /// The wallet was polled only for the exits of held positions (dropped,
    /// disabled by the owner or beyond the polled wallets): never entered.
    pub exits_only: bool,
    pub signature: String,
    pub mint: String,
    pub side: Side,
    pub slot: u64,
    pub leader_at: OffsetDateTime,
    pub detected_at: OffsetDateTime,
    pub decimals: u8,
    /// Raw units of the mint the wallet held right after the swap.
    pub held_after: u128,
    /// The swap's size in lamports; a USD quote converted at the SOL price.
    pub lamports: u128,
    /// The leader's price per whole token, in USD.
    pub price_usd: Decimal,
}

/// `amount` raw units with `decimals` as whole units; `None` if it does not
/// fit.
fn whole(amount: u128, decimals: u8) -> Option<Decimal> {
    Decimal::try_from_i128_with_scale(i128::try_from(amount).ok()?, u32::from(decimals)).ok()
}

impl LeaderSwap {
    /// `event` of `wallet`, priced with SOL at `sol_usd`. Without a SOL
    /// price a SOL-quoted swap has price 0 and a USD-quoted one 0 lamports:
    /// enough to follow a leader's exit, never to enter. `None` without a
    /// block time, or for amounts that cannot be priced.
    pub fn new(
        wallet: &str,
        probation: bool,
        event: &SwapEvent,
        sol_usd: Option<Decimal>,
        detected_at: OffsetDateTime,
    ) -> Option<Self> {
        let leader_at = OffsetDateTime::from_unix_timestamp(event.block_time?).ok()?;
        let tokens = whole(event.token_amount, event.token_decimals)?;
        let sol_usd = sol_usd.filter(|price| *price > Decimal::ZERO);
        if tokens <= Decimal::ZERO {
            return None;
        }
        let (usd, lamports) = match (event.quote, sol_usd) {
            (Quote::Sol, Some(sol_usd)) => (
                whole(event.quote_amount, SOL_DECIMALS)?.checked_mul(sol_usd)?,
                event.quote_amount,
            ),
            (Quote::Sol, None) => (Decimal::ZERO, event.quote_amount),
            (Quote::Usdc | Quote::Usdt, sol_usd) => {
                let usd = whole(event.quote_amount, USDC_DECIMALS)?;
                let lamports = match sol_usd {
                    Some(sol_usd) => usd
                        .checked_div(sol_usd)?
                        .checked_mul(Decimal::from(1_000_000_000u64))?
                        .floor()
                        .to_u128()?,
                    None => 0,
                };
                (usd, lamports)
            }
        };
        Some(Self {
            wallet: wallet.to_owned(),
            probation,
            exits_only: false,
            signature: event.signature.clone(),
            mint: event.mint.clone(),
            side: side(event.side),
            slot: event.slot,
            leader_at,
            detected_at,
            decimals: event.token_decimals,
            held_after: event.token_after,
            lamports,
            price_usd: usd.checked_div(tokens)?,
        })
    }
}

fn side(side: swaps::Side) -> Side {
    match side {
        swaps::Side::Buy => Side::Buy,
        swaps::Side::Sell => Side::Sell,
    }
}

/// `event` as the copy gates read it: SOL-quoted swaps only, other quotes
/// are left out.
pub fn scored_swap(event: &SwapEvent) -> Option<onchain_copy::Swap> {
    if event.quote != Quote::Sol {
        return None;
    }
    Some(onchain_copy::Swap {
        mint: event.mint.clone(),
        side: side(event.side),
        slot: event.slot,
        at: OffsetDateTime::from_unix_timestamp(event.block_time?).ok()?,
        token_amount: event.token_amount,
        lamports: event.quote_amount,
        fee_lamports: event.fee_lamports,
    })
}

/// Shared between the paper task, the follower and the API.
#[derive(Default)]
pub struct CopyHandle {
    /// Wallets the owner disabled since the follower last read them, so
    /// their entries stop at once. The stored flag is authoritative.
    disabled: Mutex<HashSet<String>>,
    /// Leaders of the held copy positions: polled even while paused or
    /// disabled, so their exits follow.
    held: Mutex<HashSet<String>>,
}

impl CopyHandle {
    /// Stop copying `wallet` at once (the owner disabled it). Its held
    /// positions still exit.
    pub fn disable_now(&self, wallet: &str) {
        if let Ok(mut set) = self.disabled.lock() {
            set.insert(wallet.to_owned());
        }
    }

    /// The owner enabled `wallet` again.
    pub fn clear_disabled(&self, wallet: &str) {
        if let Ok(mut set) = self.disabled.lock() {
            set.remove(wallet);
        }
    }

    /// A poisoned lock counts as disabled.
    pub fn disabled(&self, wallet: &str) -> bool {
        self.disabled
            .lock()
            .map_or(true, |set| set.contains(wallet))
    }

    pub fn held_leaders(&self) -> HashSet<String> {
        self.held.lock().map(|set| set.clone()).unwrap_or_default()
    }

    /// Set by the paper task.
    pub fn set_held_leaders(&self, leaders: HashSet<String>) {
        if let Ok(mut set) = self.held.lock() {
            *set = leaders;
        }
    }
}

/// Record a buy the full queue dropped.
async fn record_queue_full(db: &Database, swap: &LeaderSwap, version: u32) {
    let signal = Signal {
        id: uuid::Uuid::now_v7().to_string(),
        wallet: swap.wallet.clone(),
        mint: swap.mint.clone(),
        side: swap.side,
        leader_signature: swap.signature.clone(),
        slot: swap.slot,
        leader_at: swap.leader_at,
        detected_at: swap.detected_at,
        fill_at: None,
        leader_price_usd: swap.price_usd,
        our_price_usd: None,
        lateness_bps: None,
        outcome: Outcome::Skipped(SkipReason::QueueFull),
        strategy_version: version,
    };
    let _ = bounded("copy signal", store::insert_signal(db, &signal)).await;
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use time::Duration;

    use super::*;

    const WALLET: &str = "6pKzXHu1bVW9QY2HzVYtBVAp8fyhv7AjSoq2N3gX2LpQ";
    const MINT_A: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";

    fn d(value: &str) -> Decimal {
        Decimal::from_str(value).unwrap()
    }

    fn event(side: swaps::Side, quote: Quote, quote_amount: u128, after: u128) -> SwapEvent {
        SwapEvent {
            signature: "5".repeat(87),
            slot: 7,
            block_time: Some(1_700_000_000),
            mint: MINT_A.into(),
            side,
            token_amount: 2_000_000,
            token_decimals: 6,
            quote,
            quote_amount,
            token_after: after,
            fee_lamports: 5_000,
        }
    }

    #[test]
    fn leader_swaps_are_priced_in_usd_and_lamports() {
        let at = OffsetDateTime::from_unix_timestamp(1_700_000_003).unwrap();
        // 1 SOL for 2 tokens at $150 a SOL.
        let buy = event(swaps::Side::Buy, Quote::Sol, 1_000_000_000, 5_000_000);
        let swap = LeaderSwap::new(WALLET, false, &buy, Some(d("150")), at).unwrap();
        assert_eq!(swap.price_usd, d("75"));
        assert_eq!(swap.lamports, 1_000_000_000);
        assert_eq!(swap.held_after, 5_000_000);
        assert_eq!(swap.side, Side::Buy);
        assert_eq!(swap.detected_at - swap.leader_at, Duration::seconds(3));
        // No block time: not read. No SOL price: unpriced, size kept.
        let mut timeless = buy.clone();
        timeless.block_time = None;
        assert!(LeaderSwap::new(WALLET, false, &timeless, Some(d("150")), at).is_none());
        let unpriced = LeaderSwap::new(WALLET, false, &buy, None, at).unwrap();
        assert_eq!(
            (unpriced.price_usd, unpriced.lamports),
            (Decimal::ZERO, 1_000_000_000)
        );
        // Only SOL-quoted swaps are scored.
        assert!(scored_swap(&buy).is_some_and(|s| s.lamports == 1_000_000_000));
        let usdc = event(swaps::Side::Buy, Quote::Usdc, 1_000_000, 5_000_000);
        assert!(scored_swap(&usdc).is_none());
    }
}
