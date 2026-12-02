//! Rug checks: code, not LLM, for every strategy.
//!
//! At entry a token is rejected when its creator still holds more than 5% of
//! the supply, or (opt-in) when at least three distinct signers bought more
//! than 20% of the supply in the first two slots of its life: a bundled
//! launch, which costs extra calls and is often out of reach (see
//! [`Bundle::Unknown`]). While a position is held it is forced out with
//! [`crate::strategy::ExitReason::RugExit`] when the creator sold at least 1%
//! of the supply since our entry, when pool liquidity fell by the profile's
//! floor, or when no sell route was found on [`NO_ROUTE_TICKS`] ticks in a
//! row.
//!
//! Everything here works on data the caller supplies; amounts are raw token
//! units. Missing data is the caller's call: a mint that is not a pump.fun
//! coin skips the creator checks, and a creator or launch that cannot be
//! read rejects as missing data, never as passed.

use std::collections::BTreeSet;

use rust_decimal::Decimal;

use crate::strategy::bounds;
use crate::types::Position;

const BPS: u32 = 10_000;

/// Code floor of the forced exit on a liquidity drop. The profile may set a
/// lower value (exit sooner), never a higher one, and a strategy's own looser
/// `liquidity_drop_exit_bps` does not move it.
pub const RUG_EXIT_LIQUIDITY_DROP_BPS: u32 = 5_000;
/// The creator may hold at most this share of the supply at entry.
pub const MAX_CREATOR_SHARE_BPS: u32 = 500;
/// A creator sale of at least this share of the supply since entry forces
/// an exit.
pub const CREATOR_SALE_BPS: u32 = 100;
/// A bundled launch: at least this many distinct signers ...
pub const BUNDLE_MIN_SIGNERS: usize = 3;
/// ... together bought more than this share of the supply ...
pub const BUNDLE_SHARE_BPS: u32 = 2_000;
/// ... within this many slots, counting the mint's first slot.
pub const BUNDLE_SLOTS: u64 = 2;
/// Ticks in a row without a sell route that force an exit.
pub const NO_ROUTE_TICKS: u32 = 2;

/// `amount` is more than `share_bps` of `supply` (`or_equal`: at least).
fn share_above(amount: u128, supply: u64, share_bps: u32, or_equal: bool) -> bool {
    let (scaled, limit) = (
        amount * u128::from(BPS),
        u128::from(supply) * u128::from(share_bps),
    );
    scaled > limit || (or_equal && scaled == limit)
}

/// The creator holds more than [`MAX_CREATOR_SHARE_BPS`] of `supply`. A
/// supply of zero cannot be checked and rejects.
pub fn creator_holds_too_much(creator_amount: u64, supply: u64) -> bool {
    supply == 0 || share_above(creator_amount.into(), supply, MAX_CREATOR_SHARE_BPS, false)
}

/// What one signer of an early transaction received of the mint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchBuy {
    pub signer: String,
    pub slot: u64,
    pub amount: u64,
}

/// Whether a launch was bundled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bundle {
    Bundled,
    NotBundled,
    /// The launch could not be judged: rejected as missing data, never as
    /// bundled.
    Unknown,
}

/// [`Bundle::Bundled`] when at least [`BUNDLE_MIN_SIGNERS`] distinct
/// signers together bought more than [`BUNDLE_SHARE_BPS`] of `supply`
/// within [`BUNDLE_SLOTS`] slots from `first_slot`, the slot of the mint's
/// first transaction. A supply of zero cannot be judged.
pub fn bundle(buys: &[LaunchBuy], first_slot: u64, supply: u64) -> Bundle {
    let early = || {
        buys.iter()
            .filter(|b| b.amount > 0 && b.slot >= first_slot && b.slot - first_slot < BUNDLE_SLOTS)
    };
    let signers: BTreeSet<&str> = early().map(|b| b.signer.as_str()).collect();
    let bought: u128 = early().map(|b| u128::from(b.amount)).sum();
    if supply == 0 {
        Bundle::Unknown
    } else if signers.len() >= BUNDLE_MIN_SIGNERS
        && share_above(bought, supply, BUNDLE_SHARE_BPS, false)
    {
        Bundle::Bundled
    } else {
        Bundle::NotBundled
    }
}

/// The creator's balance of the mint when we entered and now, raw units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreatorHolding {
    pub at_entry: u64,
    pub now: u64,
    pub supply: u64,
}

impl CreatorHolding {
    /// Sold at least [`CREATOR_SALE_BPS`] of the supply since entry. An
    /// unknown (zero) supply never counts as a sale.
    pub fn sold(&self) -> bool {
        let sold = self.at_entry.saturating_sub(self.now);
        self.supply > 0 && sold > 0 && share_above(sold.into(), self.supply, CREATOR_SALE_BPS, true)
    }
}

/// Why a held position is cut as a rug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RugTrigger {
    CreatorSold,
    NoSellRoute,
    LiquidityDrop,
}

/// Whether `position` must be cut as a rug now. `liquidity_usd` is the pool's
/// fresh liquidity, if known; `floor_bps` the profile's floor, clamped into
/// its code bounds here so no caller can loosen it; `creator` is `None` when
/// the creator is unknown or was not read; `no_route_ticks` counts the ticks
/// in a row without a sell route.
pub fn held_trigger(
    position: &Position,
    liquidity_usd: Option<Decimal>,
    floor_bps: u32,
    creator: Option<CreatorHolding>,
    no_route_ticks: u32,
) -> Option<RugTrigger> {
    if creator.is_some_and(|c| c.sold()) {
        return Some(RugTrigger::CreatorSold);
    }
    if no_route_ticks >= NO_ROUTE_TICKS {
        return Some(RugTrigger::NoSellRoute);
    }
    let floor = floor_bps.clamp(bounds::LIQUIDITY_DROP_BPS.0, RUG_EXIT_LIQUIDITY_DROP_BPS);
    let keep = Decimal::from(BPS - floor);
    let limit = position.entry_liquidity_usd.checked_mul(keep);
    let now = liquidity_usd.and_then(|l| l.checked_mul(Decimal::from(BPS)));
    match (now, limit) {
        (Some(now), Some(limit)) if now <= limit => Some(RugTrigger::LiquidityDrop),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{d, t0};

    const SUPPLY: u64 = 1_000_000_000;

    fn buy(signer: &str, slot: u64, amount: u64) -> LaunchBuy {
        LaunchBuy {
            signer: signer.to_owned(),
            slot,
            amount,
        }
    }

    fn position() -> Position {
        Position {
            mint: "MintGood111".to_owned(),
            tokens: d("40000"),
            cost_usd: d("40"),
            opened_at: t0(),
            entry_liquidity_usd: d("200000"),
        }
    }

    #[test]
    fn creator_share_rejects_above_five_percent_only() {
        assert!(!creator_holds_too_much(0, SUPPLY));
        assert!(!creator_holds_too_much(50_000_000, SUPPLY), "exactly 5%");
        assert!(creator_holds_too_much(50_000_001, SUPPLY));
        assert!(creator_holds_too_much(0, 0), "no supply cannot be checked");
        assert!(creator_holds_too_much(u64::MAX, u64::MAX));
    }

    #[test]
    fn bundle_needs_three_signers_above_twenty_percent_in_two_slots() {
        // 3 signers with 7% each in slots 100 and 101: 21%.
        let bundled = [
            buy("A", 100, 70_000_000),
            buy("B", 100, 70_000_000),
            buy("C", 101, 70_000_000),
        ];
        assert_eq!(Bundle::Bundled, bundle(&bundled, 100, SUPPLY));

        // Exactly 20% does not reject.
        let mut at_limit = bundled.to_vec();
        at_limit[2].amount = 60_000_000;
        assert_eq!(Bundle::NotBundled, bundle(&at_limit, 100, SUPPLY));

        // Two signers, however much they bought, do not reject.
        let two = [
            buy("A", 100, 400_000_000),
            buy("A", 101, 1),
            buy("B", 100, 1),
        ];
        assert_eq!(Bundle::NotBundled, bundle(&two, 100, SUPPLY));

        // A third slot is outside the window, and so is anything before the
        // first slot.
        let mut late = bundled.to_vec();
        late[2].slot = 102;
        assert_eq!(Bundle::NotBundled, bundle(&late, 100, SUPPLY));
        late[2].slot = 99;
        assert_eq!(Bundle::NotBundled, bundle(&late, 100, SUPPLY));

        // A zero amount is not a buy.
        let mut empty = bundled.to_vec();
        empty.push(buy("D", 100, 0));
        empty[0].amount = 0;
        assert_eq!(Bundle::NotBundled, bundle(&empty, 100, SUPPLY));

        assert_eq!(bundle(&[], 100, 0), Bundle::Unknown, "no supply");
        assert_eq!(Bundle::NotBundled, bundle(&[], 100, SUPPLY));
    }

    #[test]
    fn creator_sale_fires_at_one_percent_since_entry() {
        let holding = |at_entry, now| CreatorHolding {
            at_entry,
            now,
            supply: SUPPLY,
        };
        assert!(!holding(40_000_000, 40_000_000).sold());
        assert!(!holding(40_000_000, 30_000_001).sold(), "just under 1%");
        assert!(holding(40_000_000, 30_000_000).sold(), "exactly 1%");
        assert!(holding(40_000_000, 0).sold());
        assert!(!holding(10, 50_000_000).sold(), "buying is not selling");
        let unknown = CreatorHolding {
            supply: 0,
            ..holding(40_000_000, 0)
        };
        assert!(!unknown.sold());
    }

    #[test]
    fn each_held_trigger_fires_and_none_at_the_boundaries() {
        let p = position();
        let sold = CreatorHolding {
            at_entry: 40_000_000,
            now: 30_000_000,
            supply: SUPPLY,
        };
        let kept = CreatorHolding {
            now: 30_000_001,
            ..sold
        };
        let liquid = Some(d("100000.01"));
        assert_eq!(
            held_trigger(&p, liquid, 5_000, Some(sold), 0),
            Some(RugTrigger::CreatorSold)
        );
        assert_eq!(held_trigger(&p, liquid, 5_000, Some(kept), 1), None);
        assert_eq!(
            held_trigger(&p, liquid, 5_000, None, 2),
            Some(RugTrigger::NoSellRoute)
        );
        // A 50% drop fires, just under it does not.
        assert_eq!(
            held_trigger(&p, Some(d("100000")), 5_000, None, 0),
            Some(RugTrigger::LiquidityDrop)
        );
        assert_eq!(held_trigger(&p, liquid, 5_000, None, 0), None);
        assert_eq!(
            held_trigger(&p, Some(Decimal::ZERO), 5_000, None, 0),
            Some(RugTrigger::LiquidityDrop)
        );
        // Without a fresh liquidity only the other triggers apply.
        assert_eq!(held_trigger(&p, None, 5_000, None, 1), None);
    }

    #[test]
    fn the_floor_can_be_tightened_but_never_loosened() {
        let p = position();
        // A tighter profile floor exits at a 30% drop.
        assert_eq!(
            held_trigger(&p, Some(d("140000")), 3_000, None, 0),
            Some(RugTrigger::LiquidityDrop)
        );
        assert_eq!(held_trigger(&p, Some(d("140000.01")), 3_000, None, 0), None);
        // A looser value is clamped to the code floor: a 50% drop still exits.
        for loose in [5_001, 9_000, u32::MAX] {
            assert_eq!(
                held_trigger(&p, Some(d("100000")), loose, None, 0),
                Some(RugTrigger::LiquidityDrop),
                "{loose}"
            );
        }
        // Below the code minimum it is clamped up, never to a zero drop.
        assert_eq!(held_trigger(&p, Some(d("200000")), 0, None, 0), None);
    }
}
