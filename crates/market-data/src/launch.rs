//! Who created a mint, and how its launch went, for the rug checks in
//! [`jarvis_onchain::rug`].
//!
//! The creator is read from the mint's pump.fun bonding curve, the PDA of
//! `["bonding-curve", mint]` under the pump program, which stays after the
//! coin graduates to PumpSwap. Pool accounts are not used: anyone can create
//! a PumpSwap pool and choose its `coin_creator`. In the `BondingCurve`
//! account (after the 8-byte discriminator: five u64 reserves and supply,
//! `complete` bool):
//!
//! 1. `tax_exempt_creator`, bytes `174..206`: the creator wallet passed at
//!    creation, never changed afterwards, also not on a takeover. Curves
//!    created before 2026-11-27 are shorter and read it as unset.
//! 2. Otherwise `creator`, bytes `49..81`, but only when it is a wallet (on
//!    the ed25519 curve). Fee sharing moves it to the pump fees program's
//!    `["sharing-config", mint]` PDA and holder rewards coins have the pump
//!    program's `["holder-rewards", mint]` PDA there; a PDA holds no tokens,
//!    so it says nothing about the creator: [`Creator::Unresolvable`].
//!
//! Layout, discriminator and seeds checked 2026-12-02 against the pump IDL
//! and docs at pump-fun/pump-public-docs commit `e244b35`
//! (<https://github.com/pump-fun/pump-public-docs/blob/main/idl/pump.json>,
//! `docs/BLOCK0_TAX.md`, `docs/instructions/CREATOR_FEE_SHARING.md`), and on
//! mainnet (`fixtures/launch/bonding_curve.json`). The curve is read through
//! [`CrossCheckedRpc`].
//!
//! The creator's balance is read with
//! [`CrossCheckedRpc::owner_balance`]: both providers must agree.
//!
//! [`launch_buys`] reads the first transactions of a mint for the opt-in
//! bundle check. Plain RPC lists signatures newest first, so it walks back
//! at most [`MAX_SIGNATURE_PAGES`] pages and reads at most
//! [`MAX_LAUNCH_TRANSACTIONS`] transactions; a launch out of that reach
//! (most mints older than an hour or two) is `None`, which the caller treats
//! as unknown.
// ponytail: the bundle walk reads the primary provider alone, like
// discovery; cross-check it if a lying primary ever matters for paper.
// Helius `getTransactionsForAddress` could read a launch in one call.

use ed25519_dalek::VerifyingKey;
use jarvis_onchain::rug::{LaunchBuy, BUNDLE_SLOTS};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::discovery::PUMP_PROGRAM;
use crate::pools::base58;
use crate::rpc::{CrossCheckedRpc, RawAccount, TokenAmount};
use crate::{validate_address, validate_signature, MarketDataError, Provider};

const CURVE_DISCRIMINATOR: [u8; 8] = [23, 183, 248, 55, 96, 216, 172, 96];
const CURVE_CREATOR: usize = 49;
const CURVE_TAX_EXEMPT_CREATOR: usize = 174;

/// `getSignaturesForAddress` pages of [`PAGE`] read per mint at most.
pub const MAX_SIGNATURE_PAGES: usize = 5;
const PAGE: usize = 1000;
/// Transactions of the first [`BUNDLE_SLOTS`] slots read at most.
pub const MAX_LAUNCH_TRANSACTIONS: usize = 40;

/// Supply and decimals of a mint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Launch {
    /// Raw units.
    pub supply: u64,
    pub decimals: u8,
}

/// Who created a mint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Creator {
    /// The creator's wallet.
    Wallet(String),
    /// A pump.fun coin whose creator cannot be told: a program address
    /// without a recorded creator wallet, or a curve of an unknown layout.
    Unresolvable,
    /// No pump.fun bonding curve: not a pump.fun coin.
    NotPump,
}

/// Supply and decimals of `mint`, read through both providers.
pub async fn launch(rpc: &CrossCheckedRpc, mint: &str) -> Result<Launch, MarketDataError> {
    let account = rpc.mint(mint).await?;
    Ok(Launch {
        supply: account.get().supply,
        decimals: account.get().decimals,
    })
}

/// The creator of `mint`, from its bonding curve read through both
/// providers.
pub async fn creator(rpc: &CrossCheckedRpc, mint: &str) -> Result<Creator, MarketDataError> {
    let curve = bonding_curve(mint).ok_or(MarketDataError::InvalidInput("mint"))?;
    Ok(match rpc.optional_account(&curve, "bonding curve").await? {
        Some(curve) => curve_creator(&curve),
        None => Creator::NotPump,
    })
}

/// A non-zero key at `offset`, if the data holds one.
fn key_at(data: &[u8], offset: usize) -> Option<&[u8]> {
    let key = data.get(offset..offset + 32)?;
    key.iter().any(|b| *b != 0).then_some(key)
}

/// A key that is a point on the ed25519 curve: a wallet, not a PDA.
fn is_wallet(key: &[u8]) -> bool {
    <[u8; 32]>::try_from(key).is_ok_and(|key| VerifyingKey::from_bytes(&key).is_ok())
}

/// The creator a bonding curve account names. An account of another owner
/// (lamports sent to the address of a non-pump mint) is not a curve.
fn curve_creator(account: &RawAccount) -> Creator {
    if account.owner != PUMP_PROGRAM {
        return Creator::NotPump;
    }
    let data = &account.data;
    if data.get(..8) != Some(&CURVE_DISCRIMINATOR[..]) {
        return Creator::Unresolvable;
    }
    let wallet = key_at(data, CURVE_TAX_EXEMPT_CREATOR)
        .filter(|key| is_wallet(key))
        .or_else(|| key_at(data, CURVE_CREATOR).filter(|key| is_wallet(key)));
    match wallet {
        Some(key) => Creator::Wallet(base58(key)),
        None => Creator::Unresolvable,
    }
}

/// The bonding curve PDA of `mint`: the first bump from 255 down whose
/// address is off the ed25519 curve, as Solana's `find_program_address`.
fn bonding_curve(mint: &str) -> Option<String> {
    let mint = bs58::decode(mint).into_vec().ok()?;
    let program = bs58::decode(PUMP_PROGRAM).into_vec().ok()?;
    (0..=u8::MAX).rev().find_map(|bump| {
        let hash: [u8; 32] = Sha256::new()
            .chain_update(b"bonding-curve")
            .chain_update(&mint)
            .chain_update([bump])
            .chain_update(&program)
            .chain_update(b"ProgramDerivedAddress")
            .finalize()
            .into();
        VerifyingKey::from_bytes(&hash)
            .is_err()
            .then(|| base58(&hash))
    })
}

/// What each signer received of a mint in its first slots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchBuys {
    /// Slot of the mint's first transaction.
    pub first_slot: u64,
    pub buys: Vec<LaunchBuy>,
}

#[derive(Deserialize)]
struct SignatureEntry {
    signature: String,
    slot: u64,
    err: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchTransaction {
    slot: u64,
    meta: Option<LaunchMeta>,
    transaction: LaunchBody,
}

#[derive(Deserialize)]
struct LaunchBody {
    message: LaunchMessage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchMessage {
    header: Header,
    account_keys: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    num_required_signatures: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LaunchMeta {
    err: Option<Value>,
    pre_token_balances: Option<Vec<TokenBalance>>,
    post_token_balances: Option<Vec<TokenBalance>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenBalance {
    mint: String,
    owner: Option<String>,
    ui_token_amount: TokenAmount,
}

/// The buys in the first [`BUNDLE_SLOTS`] slots of `mint`'s history, read
/// from the primary provider. `Ok(None)` when that history is out of reach:
/// more than [`MAX_SIGNATURE_PAGES`] pages, more than
/// [`MAX_LAUNCH_TRANSACTIONS`] early transactions, one that lacks token
/// balances, or no early transaction that creates the mint's first token
/// accounts (a provider without the full history). Errors, including a
/// transaction the provider does not have yet, are worth a retry; `None` is
/// not.
pub async fn launch_buys(
    rpc: &CrossCheckedRpc,
    mint: &str,
) -> Result<Option<LaunchBuys>, MarketDataError> {
    validate_address(mint)?;
    let client = rpc.primary();
    let mut before: Option<String> = None;
    let mut previous: Vec<SignatureEntry> = Vec::new();
    for _ in 0..MAX_SIGNATURE_PAGES {
        let mut config = json!({ "limit": PAGE, "commitment": "confirmed" });
        if let Some(before) = &before {
            config["before"] = json!(before);
        }
        let page: Vec<SignatureEntry> = client
            .call("getSignaturesForAddress", json!([mint, config]))
            .await?;
        if page.len() > PAGE
            || page
                .iter()
                .any(|s| validate_signature(&s.signature).is_err())
        {
            return Err(MarketDataError::InvalidData {
                provider: Provider::SolanaRpc(0),
                reason: "signature list is not a page of signatures",
            });
        }
        if page.len() == PAGE {
            before = page.last().map(|s| s.signature.clone());
            previous = page;
            continue;
        }
        // The oldest page: the first slots may reach into the one before.
        previous.extend(page);
        return early_buys(rpc, mint, previous).await;
    }
    Ok(None)
}

async fn early_buys(
    rpc: &CrossCheckedRpc,
    mint: &str,
    signatures: Vec<SignatureEntry>,
) -> Result<Option<LaunchBuys>, MarketDataError> {
    let Some(first_slot) = signatures.iter().map(|s| s.slot).min() else {
        return Ok(None);
    };
    let early: Vec<&SignatureEntry> = signatures
        .iter()
        .filter(|s| s.slot - first_slot < BUNDLE_SLOTS && s.err.is_none())
        .collect();
    if early.len() > MAX_LAUNCH_TRANSACTIONS {
        return Ok(None);
    }
    let client = rpc.primary();
    let mut buys = Vec::new();
    let mut created = false;
    for entry in early {
        let tx: Option<LaunchTransaction> = client
            .call(
                "getTransaction",
                json!([entry.signature, {
                    "encoding": "json",
                    "commitment": "confirmed",
                    "maxSupportedTransactionVersion": 1
                }]),
            )
            .await?;
        let tx = tx.ok_or(MarketDataError::NotFound("launch transaction"))?;
        match signer_buys(&tx, mint) {
            Some(found) => buys.extend(found),
            None => return Ok(None),
        }
        created |= creates_first_accounts(&tx, mint);
    }
    Ok(created.then_some(LaunchBuys { first_slot, buys }))
}

/// `tx` succeeded and holds tokens of `mint` after it but no token account
/// of `mint` before: the mint's first token accounts were created in it.
/// Without such a transaction the history did not reach the launch.
fn creates_first_accounts(tx: &LaunchTransaction, mint: &str) -> bool {
    tx.meta.as_ref().is_some_and(|meta| {
        let before = meta.pre_token_balances.iter().flatten();
        let after = meta.post_token_balances.iter().flatten();
        meta.err.is_none()
            && !before.clone().any(|b| b.mint == mint)
            && after
                .clone()
                .any(|b| b.mint == mint && b.ui_token_amount.amount > 0)
    })
}

/// What each signer of `tx` received of `mint`. A failed transaction buys
/// nothing; `None` when the token balances are missing or the header does
/// not fit the keys.
fn signer_buys(tx: &LaunchTransaction, mint: &str) -> Option<Vec<LaunchBuy>> {
    let meta = tx.meta.as_ref()?;
    if meta.err.is_some() {
        return Some(Vec::new());
    }
    let (pre, post) = (
        meta.pre_token_balances.as_ref()?,
        meta.post_token_balances.as_ref()?,
    );
    let message = &tx.transaction.message;
    let signers = message
        .account_keys
        .get(..message.header.num_required_signatures)?;
    let held = |balances: &[TokenBalance], signer: &str| -> i128 {
        balances
            .iter()
            .filter(|b| b.mint == mint && b.owner.as_deref() == Some(signer))
            .map(|b| i128::from(b.ui_token_amount.amount))
            .sum()
    };
    let mut buys = Vec::new();
    for (i, signer) in signers.iter().enumerate() {
        // A signer listed twice is one signer.
        if signers[..i].contains(signer) {
            continue;
        }
        let gained = held(post, signer) - held(pre, signer);
        if let Ok(amount @ 1..) = u64::try_from(gained) {
            buys.push(LaunchBuy {
                signer: signer.clone(),
                slot: tx.slot,
                amount,
            });
        }
    }
    Some(buys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::RpcClient;
    use crate::testutil::{ok_json, serve_with};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const CURVE: &str = include_str!("../fixtures/launch/bonding_curve.json");
    /// The mint of the fixture curve (graduated to the PumpSwap pool in
    /// `fixtures/pools/pumpswap_pool.json`) and the creator it names.
    const MINT: &str = "BfQV5EJTiwgq1ApuVXig3mfLpBsMBQBwz4m8LEzNpump";
    const CREATOR: &str = "HqW5ZXbGERcyVejfwZJWwGVMGhRRsgVyffaFhrvvzurb";

    fn account(reply: &str) -> RawAccount {
        let reply: Value = serde_json::from_str(reply).unwrap();
        let value = &reply["result"]["value"];
        RawAccount {
            owner: value["owner"].as_str().unwrap().to_owned(),
            data: STANDARD.decode(value["data"][0].as_str().unwrap()).unwrap(),
        }
    }

    #[test]
    fn derives_bonding_curve_addresses() {
        // Read from a recorded mainnet `migrate` (account #3, bump 255).
        assert_eq!(
            bonding_curve("4de4R5EtpWTGK2y2UzAv73f2zxGY2Bmb3giWkRz8pump").as_deref(),
            Some("2hH18TTS7EDsXoN5xyxUnTgtqKQMG4MShykHzR9fSjUb")
        );
        // Bump 254: the fixture curve's address.
        assert_eq!(
            bonding_curve(MINT).as_deref(),
            Some("6sFDPxh4bUWE7Gy7n6rs2opzDaUXnJBhZgLSDpjLL147")
        );
        assert_eq!(bonding_curve("not base58 0OIl"), None);
    }

    /// The fixture curve with `creator` set to `key`, grown to the 206-byte
    /// layout with `tax_exempt_creator` when `tax_exempt` is given.
    fn curve_with(key: &str, tax_exempt: Option<&str>) -> RawAccount {
        let mut curve = account(CURVE);
        let bytes = |key: &str| bs58::decode(key).into_vec().unwrap();
        curve.data[CURVE_CREATOR..CURVE_CREATOR + 32].copy_from_slice(&bytes(key));
        if let Some(tax_exempt) = tax_exempt {
            curve.data.resize(206, 0);
            curve.data[CURVE_TAX_EXEMPT_CREATOR..].copy_from_slice(&bytes(tax_exempt));
        }
        curve
    }

    #[test]
    fn the_creator_is_a_wallet_from_the_curve_or_unresolvable() {
        let wallet = |key: &str| Creator::Wallet(key.to_owned());
        assert_eq!(curve_creator(&account(CURVE)), wallet(CREATOR));
        // Fee sharing moved `creator` to `["sharing-config", mint]` under the
        // pump fees program; a holder rewards coin has the pump program's
        // `["holder-rewards", mint]` there. Both PDAs of the fixture mint.
        let sharing = "E2Jg5ekLLuK7ffp6Tg6APXBQPmYNpruJ4bmYStF6RoPQ";
        let holder_rewards = "ASvVpJsCqV9KZp2PMEQctuoZER3jbkGFokgyDF9fzYDm";
        for pda in [sharing, holder_rewards] {
            assert_eq!(curve_creator(&curve_with(pda, None)), Creator::Unresolvable);
            // A 206-byte curve records the creator wallet as tax exempt.
            assert_eq!(
                curve_creator(&curve_with(pda, Some(CREATOR))),
                wallet(CREATOR)
            );
        }
        // A tax-exempt creator that is not a wallet is ignored too.
        assert_eq!(
            curve_creator(&curve_with(CREATOR, Some(sharing))),
            wallet(CREATOR)
        );
        assert_eq!(
            curve_creator(&curve_with(holder_rewards, Some(sharing))),
            Creator::Unresolvable
        );
        // An unset tax-exempt creator falls back to a wallet `creator`.
        let mut unset = curve_with(CREATOR, Some(CREATOR));
        unset.data[CURVE_TAX_EXEMPT_CREATOR..].fill(0);
        assert_eq!(curve_creator(&unset), wallet(CREATOR));

        let mut zero = account(CURVE);
        zero.data[CURVE_CREATOR..CURVE_CREATOR + 32].fill(0);
        assert_eq!(curve_creator(&zero), Creator::Unresolvable);
        let mut short = account(CURVE);
        short.data.truncate(CURVE_CREATOR + 31);
        assert_eq!(curve_creator(&short), Creator::Unresolvable);
        let mut unknown = account(CURVE);
        unknown.data[0] ^= 1;
        assert_eq!(curve_creator(&unknown), Creator::Unresolvable);
        let mut other = account(CURVE);
        other.owner = "11111111111111111111111111111111".to_owned();
        assert_eq!(curve_creator(&other), Creator::NotPump);
    }

    #[tokio::test]
    async fn reads_the_curve_of_the_mint_through_both_providers() {
        let provider = |reply: String| async move {
            let (base, seen) = crate::testutil::serve(ok_json(&reply)).await;
            (RpcClient::plain(0, &base), seen)
        };
        let (a, seen) = provider(CURVE.to_owned()).await;
        let (b, _) = provider(CURVE.to_owned()).await;
        let rpc = CrossCheckedRpc::from_clients(a, b);
        assert_eq!(
            creator(&rpc, MINT).await.unwrap(),
            Creator::Wallet(CREATOR.to_owned())
        );
        let request = String::from_utf8(seen.lock().unwrap().clone()).unwrap();
        assert!(request.contains("6sFDPxh4bUWE7Gy7n6rs2opzDaUXnJBhZgLSDpjLL147"));

        let none = r#"{"jsonrpc":"2.0","id":1,"result":{"context":{"slot":1},"value":null}}"#;
        let (a, _) = provider(none.to_owned()).await;
        let (b, _) = provider(none.to_owned()).await;
        let rpc = CrossCheckedRpc::from_clients(a, b);
        assert_eq!(creator(&rpc, MINT).await.unwrap(), Creator::NotPump);

        let (a, _) = provider(CURVE.to_owned()).await;
        let (b, _) = provider(none.to_owned()).await;
        let rpc = CrossCheckedRpc::from_clients(a, b);
        assert!(matches!(
            creator(&rpc, MINT).await,
            Err(MarketDataError::ProviderDisagreement(_))
        ));
    }

    fn sig(n: usize) -> String {
        // 64 base58 characters, distinct per `n`.
        format!("{:A>64}", n.to_string().replace('0', "z"))
    }

    fn page(entries: &[(usize, u64, bool)]) -> Value {
        Value::Array(
            entries
                .iter()
                .map(|(n, slot, failed)| {
                    json!({"signature": sig(*n), "slot": slot,
                        "err": if *failed { json!({"InstructionError": [0, "Custom"]}) } else { Value::Null },
                        "blockTime": 1, "confirmationStatus": "finalized"})
                })
                .collect(),
        )
    }

    /// A `getTransaction` reply where each `(owner, pre, post)` is a token
    /// balance of `MINT`; the first `signers` keys sign.
    fn transaction(
        slot: u64,
        keys: &[&str],
        signers: usize,
        balances: &[(&str, u64, u64)],
    ) -> Value {
        // Only accounts that existed before (a non-zero balance) are listed.
        let side = |post: bool| {
            Value::Array(
                balances
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, pre, _))| post || *pre > 0)
                    .map(|(i, (owner, pre, after))| {
                        let amount = if post { after } else { pre };
                        json!({"accountIndex": i + signers, "mint": MINT, "owner": owner,
                            "uiTokenAmount": {"amount": amount.to_string(), "decimals": 6,
                                "uiAmount": 1.0, "uiAmountString": "1"}})
                    })
                    .collect(),
            )
        };
        json!({"slot": slot, "blockTime": 1, "meta": {"err": null, "fee": 5000,
            "preBalances": [], "postBalances": [],
            "preTokenBalances": side(false), "postTokenBalances": side(true)},
            "transaction": {"signatures": [sig(0)], "message": {
                "header": {"numRequiredSignatures": signers, "numReadonlySignedAccounts": 0,
                    "numReadonlyUnsignedAccounts": 0},
                "accountKeys": keys, "instructions": [], "recentBlockhash": "x"}}})
    }

    /// A primary provider answering signature pages in order and each
    /// transaction from `txs` by signature; counts the calls.
    async fn scripted(
        pages: Vec<Value>,
        txs: Vec<(String, Value)>,
    ) -> (CrossCheckedRpc, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let next_page = Arc::new(AtomicUsize::new(0));
        let (base, _) = serve_with(move |request| {
            counter.fetch_add(1, Ordering::SeqCst);
            let request = String::from_utf8_lossy(request);
            let result = if request.contains("getSignaturesForAddress") {
                let i = next_page.fetch_add(1, Ordering::SeqCst);
                pages.get(i).cloned().unwrap_or(json!([]))
            } else {
                txs.iter()
                    .find(|(signature, _)| request.contains(signature.as_str()))
                    .map_or(Value::Null, |(_, tx)| tx.clone())
            };
            ok_json(&json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string())
        })
        .await;
        let rpc =
            CrossCheckedRpc::from_clients(RpcClient::plain(0, &base), RpcClient::plain(1, &base));
        (rpc, calls)
    }

    #[tokio::test]
    async fn reads_the_buys_of_the_first_two_slots() {
        // Newest first: slot 102 is outside the window, 7 failed.
        let signatures = page(&[
            (9, 102, false),
            (8, 101, false),
            (7, 101, true),
            (6, 100, false),
        ]);
        let txs = vec![
            (
                sig(8),
                transaction(
                    101,
                    &["B", "C", "Vault"],
                    2,
                    &[("B", 0, 70), ("C", 5, 80), ("Vault", 500, 345)],
                ),
            ),
            (
                sig(6),
                transaction(
                    100,
                    &["A", "Vault"],
                    1,
                    // The creation: no token account of the mint before.
                    &[("A", 0, 100), ("Vault", 0, 900)],
                ),
            ),
        ];
        let (rpc, calls) = scripted(vec![signatures], txs).await;
        let launch = launch_buys(&rpc, MINT).await.unwrap().unwrap();
        assert_eq!(launch.first_slot, 100);
        let buys: Vec<(&str, u64, u64)> = launch
            .buys
            .iter()
            .map(|b| (b.signer.as_str(), b.slot, b.amount))
            .collect();
        assert_eq!(buys, vec![("B", 101, 70), ("C", 101, 75), ("A", 100, 100)]);
        // One page and the two successful early transactions.
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn out_of_reach_launches_are_none() {
        // More pages than the cap.
        let full: Vec<(usize, u64, bool)> = (0..PAGE).map(|n| (n, 500, false)).collect();
        let (rpc, calls) = scripted(vec![page(&full); MAX_SIGNATURE_PAGES + 1], Vec::new()).await;
        assert_eq!(launch_buys(&rpc, MINT).await.unwrap(), None);
        assert_eq!(calls.load(Ordering::SeqCst), MAX_SIGNATURE_PAGES);

        // Too many early transactions.
        let busy: Vec<(usize, u64, bool)> = (0..=MAX_LAUNCH_TRANSACTIONS)
            .map(|n| (n, 100, false))
            .collect();
        let (rpc, calls) = scripted(vec![page(&busy)], Vec::new()).await;
        assert_eq!(launch_buys(&rpc, MINT).await.unwrap(), None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // History that does not reach the creation, and none at all.
        let txs = vec![(sig(1), transaction(100, &["A"], 1, &[("A", 5, 10)]))];
        let (rpc, _) = scripted(vec![page(&[(1, 100, false)])], txs).await;
        assert_eq!(launch_buys(&rpc, MINT).await.unwrap(), None);
        let (rpc, _) = scripted(vec![json!([])], Vec::new()).await;
        assert_eq!(launch_buys(&rpc, MINT).await.unwrap(), None);

        // A transaction the provider does not have yet is worth a retry.
        let (rpc, _) = scripted(vec![page(&[(1, 100, false)])], Vec::new()).await;
        assert!(matches!(
            launch_buys(&rpc, MINT).await,
            Err(MarketDataError::NotFound(_))
        ));

        assert!(matches!(
            launch_buys(&rpc, "../etc").await,
            Err(MarketDataError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn the_creator_balance_must_agree() {
        let reply = |accounts: Value| {
            ok_json(
                &json!({"jsonrpc": "2.0", "id": 1,
                "result": {"context": {"slot": 1}, "value": accounts}})
                .to_string(),
            )
        };
        let account = |mint: &str, owner: &str, amount: u64| {
            json!({"pubkey": "x", "account": {"data": {"program": "spl-token", "space": 165,
                "parsed": {"type": "account", "info": {"mint": mint, "owner": owner,
                    "tokenAmount": {"amount": amount.to_string(), "decimals": 6}}}}}})
        };
        let provider = |accounts: Value| async move {
            let (base, seen) = crate::testutil::serve(reply(accounts)).await;
            (RpcClient::plain(0, &base), seen)
        };
        let two = json!([account(MINT, CREATOR, 30), account(MINT, CREATOR, 12)]);
        let (a, seen) = provider(two.clone()).await;
        let (b, _) = provider(two).await;
        let rpc = CrossCheckedRpc::from_clients(a, b);
        assert_eq!(*rpc.owner_balance(CREATOR, MINT).await.unwrap().get(), 42);
        let request = String::from_utf8(seen.lock().unwrap().clone()).unwrap();
        assert!(request.contains(r#""getTokenAccountsByOwner""#));
        assert!(request.contains(&format!(r#"{{"mint":"{MINT}"}}"#)));

        let (a, _) = provider(json!([account(MINT, CREATOR, 42)])).await;
        let (b, _) = provider(json!([account(MINT, CREATOR, 41)])).await;
        assert!(matches!(
            CrossCheckedRpc::from_clients(a, b)
                .owner_balance(CREATOR, MINT)
                .await,
            Err(MarketDataError::ProviderDisagreement(_))
        ));
        // An account of another mint or owner, or one not parsed, fails.
        for odd in [
            account(CREATOR, CREATOR, 1),
            account(MINT, MINT, 1),
            json!({"pubkey": "x", "account": {"data": ["AAAA", "base64"]}}),
        ] {
            let (a, _) = provider(json!([odd.clone()])).await;
            let (b, _) = provider(json!([odd])).await;
            assert!(CrossCheckedRpc::from_clients(a, b)
                .owner_balance(CREATOR, MINT)
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn the_first_slots_may_start_on_the_page_before() {
        let mut older: Vec<(usize, u64, bool)> =
            (0..PAGE - 1).map(|n| (n + 10, 200, false)).collect();
        older.push((1, 101, false));
        let txs = vec![
            (sig(1), transaction(101, &["A"], 1, &[("A", 0, 10)])),
            (sig(2), transaction(100, &["B"], 1, &[("B", 0, 20)])),
        ];
        let (rpc, _) = scripted(vec![page(&older), page(&[(2, 100, false)])], txs).await;
        let launch = launch_buys(&rpc, MINT).await.unwrap().unwrap();
        assert_eq!(launch.first_slot, 100);
        assert_eq!(launch.buys.len(), 2);
    }
}
