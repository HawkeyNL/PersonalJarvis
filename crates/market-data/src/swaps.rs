//! The swap one wallet made in one transaction, read from balance changes.
//!
//! Venue-agnostic: no program or instruction is decoded, so pump.fun,
//! PumpSwap, Raydium, Jupiter routes and anything else read the same way.
//! What counts is how the wallet's own holdings moved:
//!
//! - **SOL** is the wallet's lamports plus the lamports of every token
//!   account it owns before or after. That makes wrapped SOL count as SOL (a
//!   native token account's lamports are its rent plus the wrapped amount),
//!   wraps and unwraps net out, and so does the rent of a token account the
//!   wallet opens or closes. When the wallet is the fee payer (account key
//!   0) the transaction fee, priority fee included, is added back: it is not
//!   part of the price. A Jito tip or a venue's own fee is part of it. When
//!   another account pays, nothing is added back.
//! - **USDC and USDT** are the wallet's token account deltas.
//! - **The token** is the one other mint whose balance the wallet changed.
//!   Mints a route passes through and returns to zero (a Jupiter multi-hop)
//!   are ignored.
//!
//! A buy is the token going up and exactly one quote going down; a sell is
//! the reverse. Anything else is skipped with a [`SkipReason`]. All amounts
//! are raw integer units; no float is read.

use std::collections::{BTreeMap, BTreeSet};

use crate::rpc::Transaction;
use crate::{validate_address, validate_signature};

pub const WSOL_MINT: &str = "So11111111111111111111111111111111111111112";
pub const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
pub const USDT_MINT: &str = "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

/// What the token was paid with or sold for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quote {
    /// Lamports (9 decimals), native and wrapped.
    Sol,
    /// 6 decimals.
    Usdc,
    /// 6 decimals.
    Usdt,
}

/// One swap of `wallet` in one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapEvent {
    pub signature: String,
    pub slot: u64,
    pub block_time: Option<i64>,
    pub mint: String,
    pub side: Side,
    /// Raw units of `mint`, bought or sold.
    pub token_amount: u128,
    pub token_decimals: u8,
    pub quote: Quote,
    /// Raw units of `quote`, paid or received.
    pub quote_amount: u128,
    /// Raw units of `mint` in the wallet's token accounts that appear in
    /// the transaction, after it. An undercount when the wallet also holds
    /// the mint in an account the transaction does not touch.
    pub token_after: u128,
    /// The transaction fee, priority fee included, when the wallet paid it
    /// (account key 0); otherwise 0.
    pub fee_lamports: u64,
}

/// Why a transaction is not read as a swap, for metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The transaction failed; nothing but the fee moved.
    Failed,
    /// Neither the wallet nor a token account it owns is in the transaction.
    NotInvolved,
    /// Balances are missing or do not line up with the account keys, or
    /// the signature or mint is not valid base58.
    Malformed,
    /// No token other than SOL, USDC and USDT changed for the wallet.
    NoTokenChange,
    /// The token moved but no quote moved the other way: a transfer.
    Transfer,
    /// More than one token, or more than one quote, moved.
    Ambiguous,
}

/// The swap `wallet` made in `tx` (see the module docs).
pub fn parse_swap(tx: &Transaction, wallet: &str) -> Result<SwapEvent, SkipReason> {
    let meta = tx.meta.as_ref().ok_or(SkipReason::Malformed)?;
    if meta.err.is_some() {
        return Err(SkipReason::Failed);
    }
    let (Some(pre_tokens), Some(post_tokens)) =
        (&meta.pre_token_balances, &meta.post_token_balances)
    else {
        return Err(SkipReason::Malformed);
    };
    let keys = tx.account_keys();
    if meta.pre_balances.len() != keys.len() || meta.post_balances.len() != keys.len() {
        return Err(SkipReason::Malformed);
    }
    let signature = tx
        .transaction
        .signatures
        .first()
        .filter(|signature| validate_signature(signature).is_ok())
        .ok_or(SkipReason::Malformed)?;
    // Keys are unique in a real transaction; a repeated wallet key would
    // count its lamports twice.
    let mut wallet_keys = (0..keys.len()).filter(|&i| keys[i] == wallet);
    let wallet_index = wallet_keys.next();
    if wallet_keys.next().is_some() {
        return Err(SkipReason::Malformed);
    }
    let lamports = |i: usize| i128::from(meta.post_balances[i]) - i128::from(meta.pre_balances[i]);

    // The wallet's token accounts and its net change per mint. An account
    // missing before was opened, one missing after was closed.
    let mut accounts = BTreeSet::new();
    let mut mints: BTreeMap<&str, (i128, u8)> = BTreeMap::new();
    let mut after: BTreeMap<&str, u128> = BTreeMap::new();
    for (balances, sign) in [(pre_tokens, -1), (post_tokens, 1)] {
        let mut listed = BTreeSet::new();
        for balance in balances {
            if !listed.insert(balance.account_index) {
                return Err(SkipReason::Malformed);
            }
            if balance.owner.as_deref() != Some(wallet) {
                continue;
            }
            if balance.account_index >= keys.len() || Some(balance.account_index) == wallet_index {
                return Err(SkipReason::Malformed);
            }
            accounts.insert(balance.account_index);
            let amount = &balance.ui_token_amount;
            let (delta, decimals) = mints.entry(&balance.mint).or_insert((0, amount.decimals));
            if *decimals != amount.decimals {
                return Err(SkipReason::Malformed);
            }
            *delta += sign * i128::from(amount.amount);
            if sign > 0 {
                *after.entry(&balance.mint).or_default() += u128::from(amount.amount);
            }
        }
    }

    if wallet_index.is_none() && accounts.is_empty() {
        return Err(SkipReason::NotInvolved);
    }
    // ponytail: a buy that opens the token account and also leaves rent in
    // another new account the wallet does not own (a venue's per-user PDA)
    // counts that rent as price (about 0.002 SOL); read the program's
    // accounts if small trades need exact prices.
    let mut sol: i128 = accounts.iter().map(|&i| lamports(i)).sum();
    let mut fee_lamports = 0;
    if let Some(i) = wallet_index {
        sol += lamports(i);
        if i == 0 {
            sol += i128::from(meta.fee);
            fee_lamports = meta.fee;
        }
    }
    // Wrapped SOL is already in the lamports above.
    mints.remove(WSOL_MINT);
    let mut quote_delta = |mint| mints.remove(mint).map_or(0, |(delta, _)| delta);
    let quotes = [
        (Quote::Sol, sol),
        (Quote::Usdc, quote_delta(USDC_MINT)),
        (Quote::Usdt, quote_delta(USDT_MINT)),
    ];

    let mut moved = mints.into_iter().filter(|(_, (delta, _))| *delta != 0);
    let (mint, (delta, decimals)) = moved.next().ok_or(SkipReason::NoTokenChange)?;
    if moved.next().is_some() {
        return Err(SkipReason::Ambiguous);
    }
    if validate_address(mint).is_err() {
        return Err(SkipReason::Malformed);
    }
    let mut paid = quotes
        .into_iter()
        .filter(|(_, quote)| quote.signum() == -delta.signum());
    let (quote, quote_amount) = paid.next().ok_or(SkipReason::Transfer)?;
    if paid.next().is_some() {
        return Err(SkipReason::Ambiguous);
    }
    Ok(SwapEvent {
        signature: signature.clone(),
        slot: tx.slot,
        block_time: tx.block_time,
        mint: mint.to_owned(),
        side: if delta > 0 { Side::Buy } else { Side::Sell },
        token_amount: delta.unsigned_abs(),
        token_decimals: decimals,
        quote,
        quote_amount: quote_amount.unsigned_abs(),
        token_after: after.get(mint).copied().unwrap_or(0),
        fee_lamports,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    // Hand-built `getTransaction` replies (`json` encoding) in the shape the
    // RPC returns: lamports conserved apart from the fee, wallet token
    // accounts opened and closed as the venues do it.
    const PUMP_CURVE_BUY: &str = include_str!("../fixtures/swaps/pump_curve_buy.json");
    const PUMPSWAP_SELL: &str = include_str!("../fixtures/swaps/pumpswap_sell.json");
    const RAYDIUM_CPMM_BUY: &str = include_str!("../fixtures/swaps/raydium_cpmm_buy.json");
    const JUPITER_MULTIHOP_BUY: &str = include_str!("../fixtures/swaps/jupiter_multihop_buy.json");
    const WSOL_UNWRAP_SELL: &str = include_str!("../fixtures/swaps/wsol_unwrap_sell.json");
    const PUMPSWAP_BUY_LOOKUP: &str =
        include_str!("../fixtures/swaps/pumpswap_buy_lookup_accounts.json");
    const FAILED_BUY: &str = include_str!("../fixtures/swaps/failed_buy.json");
    const TRANSFER_IN: &str = include_str!("../fixtures/swaps/transfer_in.json");
    const WALLET_NOT_IN_TX: &str = include_str!("../fixtures/swaps/wallet_not_in_tx.json");

    const WALLET: &str = "6pKzXHu1bVW9QY2HzVYtBVAp8fyhv7AjSoq2N3gX2LpQ";

    fn edited(reply: &str, edit: impl FnOnce(&mut Value)) -> Transaction {
        let mut reply: Value = serde_json::from_str(reply).unwrap();
        edit(&mut reply["result"]);
        serde_json::from_value(reply["result"].take()).unwrap()
    }

    fn swap(reply: &str) -> Result<SwapEvent, SkipReason> {
        parse_swap(&edited(reply, |_| ()), WALLET)
    }

    /// `(side, mint, token amount, decimals, quote, quote amount)`.
    fn summary(event: &SwapEvent) -> (Side, &str, u128, u8, Quote, u128) {
        (
            event.side,
            event.mint.as_str(),
            event.token_amount,
            event.token_decimals,
            event.quote,
            event.quote_amount,
        )
    }

    #[test]
    fn pump_curve_buy_counts_venue_fees_but_not_rent_or_network_fee() {
        let event = swap(PUMP_CURVE_BUY).unwrap();
        // 0.5 SOL to the curve, 1% protocol and 0.05% creator fee.
        assert_eq!(
            summary(&event),
            (
                Side::Buy,
                "JsXXDUNF67wnJJUPRftWJrHWAJWs1SDWLCkRbmyspump",
                15_234_567_890_123,
                6,
                Quote::Sol,
                505_250_000
            )
        );
        assert_eq!(
            (event.signature.as_str(), event.slot, event.block_time),
            (
                "4rnsnsk6HDumbtjkuG6EXJ21gEsyyjTXUNkhm8Q4UBWMW1iQLKWQYYZuipf8eeZUaaaBi67529G1k83y3ycc6vau",
                384_841_558,
                Some(1_796_228_423)
            )
        );
    }

    #[test]
    fn pumpswap_sell_reads_loaded_keys_and_a_temporary_wsol_account() {
        assert_eq!(
            summary(&swap(PUMPSWAP_SELL).unwrap()),
            (
                Side::Sell,
                "cXRHDLphkv96V1BCBSfmj8CcoytKZzgho19F3Kq5pump",
                5_000_000_000_000,
                6,
                Quote::Sol,
                800_000_000
            )
        );
    }

    #[test]
    fn wallet_accounts_from_a_lookup_table_follow_the_v0_key_order() {
        // Static, then loaded writable (the wallet's wSOL and token
        // accounts), then loaded readonly keys: a wrong order would read
        // another account's lamports and miss the 0.3 SOL.
        assert_eq!(
            summary(&swap(PUMPSWAP_BUY_LOOKUP).unwrap()),
            (
                Side::Buy,
                "TUvwHusXyM5dF7skKD6UPgjCQhwCwMEZhLN3eaeJpump",
                2_468_000_000_000,
                6,
                Quote::Sol,
                300_000_000
            )
        );
    }

    #[test]
    fn raydium_buy_paid_from_a_held_wsol_account() {
        let event = swap(RAYDIUM_CPMM_BUY).unwrap();
        assert_eq!(
            (event.side, event.token_amount, event.token_decimals),
            (Side::Buy, 42_000_000_000_000, 9)
        );
        assert_eq!((event.quote, event.quote_amount), (Quote::Sol, 250_000_000));
    }

    #[test]
    fn jupiter_multihop_ignores_the_intermediate_mint() {
        let event = swap(JUPITER_MULTIHOP_BUY).unwrap();
        assert_eq!(
            (
                event.side,
                event.token_amount,
                event.quote,
                event.quote_amount
            ),
            (Side::Buy, 3_333_000_000, Quote::Sol, 1_000_000_000)
        );
    }

    #[test]
    fn unwrap_and_close_in_the_same_transaction_nets_out() {
        let event = swap(WSOL_UNWRAP_SELL).unwrap();
        assert_eq!(
            (
                event.side,
                event.token_amount,
                event.quote,
                event.quote_amount
            ),
            (Side::Sell, 7_777_000_000, Quote::Sol, 400_000_000)
        );
    }

    #[test]
    fn failed_transfers_and_other_wallets_are_skipped() {
        assert_eq!(swap(FAILED_BUY), Err(SkipReason::Failed));
        assert_eq!(swap(TRANSFER_IN), Err(SkipReason::Transfer));
        assert_eq!(swap(WALLET_NOT_IN_TX), Err(SkipReason::NotInvolved));
        // A wallet in the keys whose holdings did not change.
        let tx = edited(TRANSFER_IN, |_| ());
        let sender = tx.account_keys()[0].to_owned();
        assert_eq!(parse_swap(&tx, &sender), Err(SkipReason::Transfer));
        let mint_key = tx.account_keys()[4].to_owned();
        assert_eq!(parse_swap(&tx, &mint_key), Err(SkipReason::NoTokenChange));
    }

    #[test]
    fn the_fee_is_added_back_only_for_the_fee_payer() {
        // Move the wallet off key 0: another account is now the fee payer,
        // so the 65,000 lamports the wallet lost are no longer added back.
        let tx = edited(RAYDIUM_CPMM_BUY, |r| {
            let keys = r["transaction"]["message"]["accountKeys"]
                .as_array_mut()
                .unwrap();
            keys.swap(0, 7);
            for list in ["preBalances", "postBalances"] {
                r["meta"][list].as_array_mut().unwrap().swap(0, 7);
            }
            for list in ["preTokenBalances", "postTokenBalances"] {
                for balance in r["meta"][list].as_array_mut().unwrap() {
                    if balance["accountIndex"] == 7 {
                        balance["accountIndex"] = 0.into();
                    }
                }
            }
        });
        let event = parse_swap(&tx, WALLET).unwrap();
        assert_eq!(event.quote_amount, 250_000_000 + 65_000);
        assert_eq!(event.fee_lamports, 0);
        assert_ne!(tx.fee_payer(), Some(WALLET));
        assert_eq!(swap(RAYDIUM_CPMM_BUY).unwrap().fee_lamports, 65_000);
        assert_eq!(edited(RAYDIUM_CPMM_BUY, |_| ()).fee_payer(), Some(WALLET));
    }

    #[test]
    fn the_balance_after_is_the_wallets_whole_holding() {
        // A buy on top of a held bag, a partial sell and a first buy.
        assert_eq!(
            swap(RAYDIUM_CPMM_BUY).unwrap().token_after,
            42_010_000_000_000
        );
        assert_eq!(swap(PUMPSWAP_SELL).unwrap().token_after, 1_000_000_000_000);
        assert_eq!(
            swap(PUMP_CURVE_BUY).unwrap().token_after,
            15_234_567_890_123
        );
    }

    #[test]
    fn usdc_quote_and_ambiguous_quotes() {
        // Pay with USDC from the wallet's USDC account instead of SOL.
        let usdc_buy = |r: &mut Value| {
            r["meta"]["postTokenBalances"][0]["uiTokenAmount"]["amount"] = "2500000".into();
            let wrap = r["meta"]["preBalances"][0].as_u64().unwrap() - 1_000_000_000;
            r["meta"]["preBalances"][0] = wrap.into();
        };
        let event = parse_swap(&edited(JUPITER_MULTIHOP_BUY, usdc_buy), WALLET).unwrap();
        assert_eq!((event.quote, event.quote_amount), (Quote::Usdc, 10_000_000));

        // Paying with both SOL and USDC cannot be priced.
        let both = edited(JUPITER_MULTIHOP_BUY, |r| {
            r["meta"]["postTokenBalances"][0]["uiTokenAmount"]["amount"] = "2500000".into();
        });
        assert_eq!(parse_swap(&both, WALLET), Err(SkipReason::Ambiguous));
    }

    #[test]
    fn a_non_quote_intermediate_mint_that_nets_to_zero_is_ignored() {
        // Route through the wallet's account of another memecoin instead of
        // USDC, leaving it where it was.
        let tx = edited(JUPITER_MULTIHOP_BUY, |r| {
            for list in ["preTokenBalances", "postTokenBalances"] {
                r["meta"][list][0]["mint"] = "4de4R5EtpWTGK2y2UzAv73f2zxGY2Bmb3giWkRz8pump".into();
            }
        });
        let event = parse_swap(&tx, WALLET).unwrap();
        assert_eq!(
            (
                event.side,
                event.token_amount,
                event.quote,
                event.quote_amount
            ),
            (Side::Buy, 3_333_000_000, Quote::Sol, 1_000_000_000)
        );
    }

    #[test]
    fn two_tokens_moving_is_ambiguous() {
        // The intermediate leg leaves a remainder of a second token.
        let tx = edited(JUPITER_MULTIHOP_BUY, |r| {
            r["meta"]["postTokenBalances"][0]["mint"] =
                "4de4R5EtpWTGK2y2UzAv73f2zxGY2Bmb3giWkRz8pump".into();
        });
        assert_eq!(parse_swap(&tx, WALLET), Err(SkipReason::Ambiguous));
    }

    #[test]
    fn malformed_balances_are_skipped() {
        type Edit = fn(&mut Value);
        let cases: [(&str, Edit); 11] = [
            (PUMP_CURVE_BUY, |r| r["meta"] = Value::Null),
            (PUMP_CURVE_BUY, |r| {
                r["meta"]["preBalances"].as_array_mut().unwrap().truncate(3)
            }),
            (PUMP_CURVE_BUY, |r| {
                r["meta"]["preTokenBalances"] = Value::Null
            }),
            (PUMP_CURVE_BUY, |r| {
                r["meta"]["postTokenBalances"][1]["accountIndex"] = 99.into()
            }),
            (PUMP_CURVE_BUY, |r| {
                r["transaction"]["signatures"] = serde_json::json!([])
            }),
            (PUMP_CURVE_BUY, |r| {
                r["transaction"]["signatures"][0] = "not/a/signature".into()
            }),
            (PUMP_CURVE_BUY, |r| {
                r["meta"]["postTokenBalances"][1]["mint"] = "not/a/mint".into()
            }),
            // The same token account listed twice.
            (PUMP_CURVE_BUY, |r| {
                let first = r["meta"]["postTokenBalances"][0].clone();
                r["meta"]["postTokenBalances"]
                    .as_array_mut()
                    .unwrap()
                    .push(first)
            }),
            // A wallet token account at the wallet's own key.
            (PUMP_CURVE_BUY, |r| {
                r["meta"]["postTokenBalances"][1]["accountIndex"] = 0.into()
            }),
            // The wallet key twice.
            (PUMP_CURVE_BUY, |r| {
                r["transaction"]["message"]["accountKeys"][12] = WALLET.into()
            }),
            // The wallet's token account changes decimals.
            (PUMPSWAP_SELL, |r| {
                r["meta"]["postTokenBalances"][0]["uiTokenAmount"]["decimals"] = 9.into()
            }),
        ];
        for (reply, edit) in cases {
            let tx = edited(reply, edit);
            assert_eq!(parse_swap(&tx, WALLET), Err(SkipReason::Malformed));
        }
        // Amounts are integer strings, never floats.
        let mut reply: Value = serde_json::from_str(PUMP_CURVE_BUY).unwrap();
        reply["result"]["meta"]["postTokenBalances"][1]["uiTokenAmount"]["amount"] = 1.5.into();
        assert!(serde_json::from_value::<Transaction>(reply["result"].take()).is_err());
    }
}
