//! DexScreener public API (no key): Solana pairs by token or by pair address.
//!
//! "Boosts" are paid promotion. They are kept on [`Pair`] so they can be
//! shown and audited, and [`crate::snapshot`] copies them into the snapshot,
//! where no rule may treat them as a positive signal.
//!
//! Only numbers are read for strategy use: prices, liquidity, volume,
//! transaction counts, price changes and pool age. Token names, symbols and
//! the `info` block (image, websites, socials) are never deserialized. A
//! window DexScreener leaves out stays `None`; a number outside a sane range
//! (see the `MAX_*` caps) also becomes `None`, so the caller sees "unknown"
//! and takes the strict side. A pool with text where a number belongs is
//! dropped on its own (see [`TokenPairs::dropped`]), so one junk pool cannot
//! hide the other mints of a batch.

use std::ops::RangeInclusive;
use std::time::Duration;

use reqwest::Url;
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer};

use crate::http::{checked_url, Http};
use crate::{opt_decimal, validate_address, MarketDataError, Provider};

const BASE: &str = "https://api.dexscreener.com";
/// The documented limit for the pair and token endpoints is 300 requests/min;
/// 250 ms keeps us at 240.
const GAP: Duration = Duration::from_millis(250);
/// The tokens endpoint takes at most 30 addresses per call.
pub const MAX_TOKENS_PER_CALL: usize = 30;
/// A USD amount (liquidity, volume) above this is junk and becomes `None`.
pub const MAX_USD: u64 = 1_000_000_000_000;
/// A buy or sell count above this in one window is junk and makes the window `None`.
pub const MAX_TXNS: u32 = 10_000_000;
/// A price change above this many percent (+10,000x) is junk and becomes
/// `None`; so is one below -100%.
pub const MAX_PRICE_CHANGE_PCT: u64 = 1_000_000;

/// One pool as DexScreener reports it. Unknown or missing fields stay `None`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pair {
    pub chain_id: String,
    pub dex_id: String,
    pub pair_address: String,
    pub base_token: PairToken,
    pub quote_token: PairToken,
    #[serde(default, deserialize_with = "opt_decimal")]
    pub price_usd: Option<Decimal>,
    #[serde(default)]
    pub liquidity: Option<Liquidity>,
    #[serde(default)]
    pub txns: Option<Txns>,
    #[serde(default)]
    pub volume: Option<Volume>,
    #[serde(default)]
    pub price_change: Option<PriceChange>,
    /// Pool creation time in Unix milliseconds.
    #[serde(default)]
    pub pair_created_at: Option<i64>,
    #[serde(default)]
    pub boosts: Option<Boosts>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct PairToken {
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Liquidity {
    #[serde(default, deserialize_with = "usd")]
    pub usd: Option<Decimal>,
}

/// Buys and sells per window (5 min, 1 h, 6 h, 24 h).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Txns {
    #[serde(default, deserialize_with = "counts")]
    pub m5: Option<BuysSells>,
    #[serde(default, deserialize_with = "counts")]
    pub h1: Option<BuysSells>,
    #[serde(default, deserialize_with = "counts")]
    pub h6: Option<BuysSells>,
    #[serde(default, deserialize_with = "counts")]
    pub h24: Option<BuysSells>,
}

/// Traded volume in USD per window.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Volume {
    #[serde(default, deserialize_with = "usd")]
    pub m5: Option<Decimal>,
    #[serde(default, deserialize_with = "usd")]
    pub h1: Option<Decimal>,
    #[serde(default, deserialize_with = "usd")]
    pub h6: Option<Decimal>,
    #[serde(default, deserialize_with = "usd")]
    pub h24: Option<Decimal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct BuysSells {
    pub buys: u32,
    pub sells: u32,
}

/// Price changes in percent (`12.5` = +12.5%).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct PriceChange {
    #[serde(default, deserialize_with = "pct")]
    pub m5: Option<Decimal>,
    #[serde(default, deserialize_with = "pct")]
    pub h1: Option<Decimal>,
    #[serde(default, deserialize_with = "pct")]
    pub h6: Option<Decimal>,
}

/// A USD amount in `0..=MAX_USD`, else `None`.
fn usd<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Decimal>, D::Error> {
    in_range(d, Decimal::ZERO..=Decimal::from(MAX_USD))
}

/// A price change in `-100..=MAX_PRICE_CHANGE_PCT` percent, else `None`.
fn pct<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Decimal>, D::Error> {
    in_range(
        d,
        -Decimal::ONE_HUNDRED..=Decimal::from(MAX_PRICE_CHANGE_PCT),
    )
}

/// Like [`opt_decimal`], but a value outside `range`, or a JSON number too
/// large for `Decimal`, is `None`. Text that is not a number still fails.
fn in_range<'de, D: Deserializer<'de>>(
    d: D,
    range: RangeInclusive<Decimal>,
) -> Result<Option<Decimal>, D::Error> {
    use serde::de::Error;
    let value = Option::<serde_json::Value>::deserialize(d)?.unwrap_or_default();
    let is_number = value.is_number();
    let parsed = match opt_decimal(value) {
        Ok(parsed) => parsed,
        Err(_) if is_number => None,
        Err(error) => return Err(D::Error::custom(error)),
    };
    Ok(parsed.filter(|v| range.contains(v)))
}

#[derive(Deserialize)]
struct RawCounts {
    buys: Option<u64>,
    sells: Option<u64>,
}

/// A window with both counts at most `MAX_TXNS`, else `None`. Negative or
/// fractional counts still fail the pool.
fn counts<'de, D: Deserializer<'de>>(d: D) -> Result<Option<BuysSells>, D::Error> {
    let Some(raw) = Option::<RawCounts>::deserialize(d)? else {
        return Ok(None);
    };
    let count = |n: Option<u64>| {
        n.filter(|n| *n <= u64::from(MAX_TXNS))
            .and_then(|n| u32::try_from(n).ok())
    };
    Ok(count(raw.buys)
        .zip(count(raw.sells))
        .map(|(buys, sells)| BuysSells { buys, sells }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Boosts {
    #[serde(default)]
    pub active: u32,
}

/// What [`DexScreenerClient::tokens`] could decode.
#[derive(Debug, Default)]
pub struct TokenPairs {
    pub pairs: Vec<Pair>,
    /// Pools in the reply that failed to decode and were left out.
    pub dropped: Vec<DroppedPool>,
}

/// A pool left out of [`TokenPairs`], with what could still be read of it,
/// so a caller can tell whether a mint lost its deepest pool.
#[derive(Debug, Clone, PartialEq)]
pub struct DroppedPool {
    /// The base token, when it is a valid address.
    pub mint: Option<String>,
    /// Pool liquidity, when it is a number in range.
    pub liquidity_usd: Option<Decimal>,
}

#[derive(Deserialize)]
struct PairsReply {
    #[serde(default)]
    pairs: Option<Vec<Pair>>,
}

pub struct DexScreenerClient {
    http: Http,
    base: String,
}

impl DexScreenerClient {
    pub fn new() -> Result<Self, MarketDataError> {
        checked_url(BASE)?;
        Ok(Self {
            http: Http::new(Provider::DexScreener, GAP)?,
            base: BASE.to_owned(),
        })
    }

    #[cfg(test)]
    pub(crate) fn plain(base: &str) -> Self {
        Self {
            http: Http::plain(Provider::DexScreener, Duration::ZERO),
            base: base.to_owned(),
        }
    }

    fn url(&self, path: &str) -> Result<Url, MarketDataError> {
        Url::parse(&format!("{}{path}", self.base)).map_err(|_| MarketDataError::InvalidUrl)
    }

    /// Pairs for up to [`MAX_TOKENS_PER_CALL`] Solana token mints
    /// (`GET /tokens/v1/solana/{addresses}`). Each pool is decoded on its
    /// own: one that fails is left out and counted, the rest come through.
    pub async fn tokens(&self, mints: &[&str]) -> Result<TokenPairs, MarketDataError> {
        if mints.is_empty() || mints.len() > MAX_TOKENS_PER_CALL {
            return Err(MarketDataError::InvalidInput("1 to 30 token addresses"));
        }
        for mint in mints {
            validate_address(mint)?;
        }
        let url = self.url(&format!("/tokens/v1/solana/{}", mints.join(",")))?;
        let pools: Vec<serde_json::Value> = self.http.json(self.http.get(url)).await?;
        let mut dropped = Vec::new();
        let pairs = pools
            .iter()
            .filter_map(|pool| {
                Pair::deserialize(pool)
                    .map_err(|_| dropped.push(dropped_pool(pool)))
                    .ok()
            })
            .collect();
        Ok(TokenPairs {
            pairs: solana_only(pairs),
            dropped,
        })
    }

    /// One Solana pair by pool address (`GET /latest/dex/pairs/solana/{pair}`).
    pub async fn pair(&self, pair_address: &str) -> Result<Option<Pair>, MarketDataError> {
        validate_address(pair_address)?;
        let url = self.url(&format!("/latest/dex/pairs/solana/{pair_address}"))?;
        let reply: PairsReply = self.http.json(self.http.get(url)).await?;
        Ok(solana_only(reply.pairs.unwrap_or_default())
            .into_iter()
            .find(|p| p.pair_address == pair_address))
    }
}

fn dropped_pool(pool: &serde_json::Value) -> DroppedPool {
    DroppedPool {
        mint: pool
            .pointer("/baseToken/address")
            .and_then(serde_json::Value::as_str)
            .filter(|mint| validate_address(mint).is_ok())
            .map(str::to_owned),
        liquidity_usd: pool
            .pointer("/liquidity/usd")
            .and_then(|usd_value| usd(usd_value).ok().flatten()),
    }
}

/// Split the mints of one watch sweep into [`DexScreenerClient::tokens`]
/// calls: duplicates dropped (first seen wins), at most
/// [`MAX_TOKENS_PER_CALL`] per call. Addresses are validated by `tokens`.
pub fn token_batches<'a>(mints: &[&'a str]) -> Vec<Vec<&'a str>> {
    let mut seen = std::collections::HashSet::new();
    let unique: Vec<&str> = mints.iter().copied().filter(|m| seen.insert(*m)).collect();
    unique
        .chunks(MAX_TOKENS_PER_CALL)
        .map(<[&str]>::to_vec)
        .collect()
}

/// Drop anything the API returns for another chain.
fn solana_only(pairs: Vec<Pair>) -> Vec<Pair> {
    pairs
        .into_iter()
        .filter(|p| p.chain_id == "solana")
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{ok_json, serve};

    const MINT: &str = "7GCihgDB8fe6KNjn2MYtkzZcRjQy3t9GHdC8uHYmW2hr";
    const PAIR: &str = "5zpyutJu9ee6jFymDGoK7F6S5Kczqtc9FomP3ueKuyA9";

    #[tokio::test]
    async fn parses_tokens_fixture_and_drops_other_chains() {
        let (base, seen) =
            serve(ok_json(include_str!("../fixtures/dexscreener_tokens.json"))).await;
        let reply = DexScreenerClient::plain(&base)
            .tokens(&[MINT])
            .await
            .unwrap();
        assert!(reply.dropped.is_empty());
        let pairs = reply.pairs;
        assert_eq!(pairs.len(), 2);
        let main = &pairs[0];
        assert_eq!(main.base_token.address, MINT);
        assert_eq!(main.price_usd, Some("0.0004213".parse().unwrap()));
        assert_eq!(
            main.liquidity.as_ref().unwrap().usd,
            Some("184532.17".parse().unwrap())
        );
        assert_eq!(
            main.txns.as_ref().unwrap().m5,
            Some(BuysSells {
                buys: 41,
                sells: 17
            })
        );
        let bs = |buys, sells| Some(BuysSells { buys, sells });
        assert_eq!(
            main.txns,
            Some(Txns {
                m5: bs(41, 17),
                h1: bs(512, 330),
                h6: bs(2210, 1904),
                h24: bs(8122, 7001),
            })
        );
        assert_eq!(
            main.volume,
            Some(Volume {
                m5: Some(d("4301.77")),
                h1: Some(d("51022.9")),
                h6: Some(d("301220.1")),
                h24: Some(d("1250331.42")),
            })
        );
        assert_eq!(
            main.price_change,
            Some(PriceChange {
                m5: Some(d("3.25")),
                h1: Some(d("-4.1")),
                h6: Some(d("22.7")),
            })
        );
        assert_eq!(main.pair_created_at, Some(1_761_900_000_000));
        assert_eq!(main.boosts, Some(Boosts { active: 500 }));
        // The second pool lacks most fields: they stay unknown.
        assert_eq!(pairs[1].price_usd, None);
        assert_eq!(pairs[1].liquidity, None);
        assert_eq!(pairs[1].txns, None);
        assert_eq!(pairs[1].volume, None);
        assert_eq!(pairs[1].price_change, None);
        let request = String::from_utf8(seen.lock().unwrap().clone()).unwrap();
        assert!(request.starts_with(&format!("GET /tokens/v1/solana/{MINT} ")));
    }

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    /// A minimal Solana pair with `extra` fields merged in.
    fn parse(extra: serde_json::Value) -> Result<Pair, serde_json::Error> {
        let mut pair = serde_json::json!({
            "chainId": "solana",
            "dexId": "raydium",
            "pairAddress": PAIR,
            "baseToken": { "address": MINT },
            "quoteToken": { "address": MINT },
        });
        for (key, value) in extra.as_object().unwrap() {
            pair[key] = value.clone();
        }
        serde_json::from_value(pair)
    }

    #[test]
    fn missing_windows_stay_unknown() {
        let pair = parse(serde_json::json!({
            "txns": { "h1": { "buys": 3, "sells": 1 }, "h6": null },
            "volume": { "h24": 10 },
            "priceChange": {},
            "liquidity": {},
        }))
        .unwrap();
        assert_eq!(
            pair.txns,
            Some(Txns {
                h1: Some(BuysSells { buys: 3, sells: 1 }),
                ..Txns::default()
            })
        );
        assert_eq!(
            pair.volume,
            Some(Volume {
                h24: Some(d("10")),
                ..Volume::default()
            })
        );
        assert_eq!(pair.price_change, Some(PriceChange::default()));
        assert_eq!(pair.liquidity, Some(Liquidity { usd: None }));
        assert_eq!(pair.pair_created_at, None);
    }

    #[test]
    fn out_of_range_numbers_become_unknown() {
        let pair = parse(serde_json::json!({
            "txns": {
                "m5": { "buys": 10_000_001, "sells": 0 },
                "h1": { "buys": 1, "sells": 18_000_000_000_000_000_000_u64 },
                "h6": { "buys": 10_000_000, "sells": 0 },
                "h24": { "buys": 5 },
            },
            "volume": { "m5": -1, "h1": 1e300, "h6": "1000000000001", "h24": 1e12 },
            "priceChange": { "m5": -100.5, "h1": 1000001, "h6": -100 },
            "liquidity": { "usd": -5 },
        }))
        .unwrap();
        let txns = pair.txns.unwrap();
        assert_eq!((txns.m5, txns.h1, txns.h24), (None, None, None));
        assert_eq!(
            txns.h6,
            Some(BuysSells {
                buys: 10_000_000,
                sells: 0
            })
        );
        assert_eq!(
            pair.volume,
            Some(Volume {
                h24: Some(d("1000000000000")),
                ..Volume::default()
            })
        );
        assert_eq!(
            pair.price_change,
            Some(PriceChange {
                h6: Some(d("-100")),
                ..PriceChange::default()
            })
        );
        assert_eq!(pair.liquidity, Some(Liquidity { usd: None }));
    }

    #[test]
    fn text_or_negative_counts_fail_the_pool() {
        for extra in [
            serde_json::json!({ "txns": { "h1": { "buys": -1, "sells": 0 } } }),
            serde_json::json!({ "txns": { "h24": { "buys": 1.5, "sells": 0 } } }),
            serde_json::json!({ "volume": { "h1": "NaN" } }),
            serde_json::json!({ "volume": { "h6": "inf" } }),
            serde_json::json!({ "volume": { "m5": "lots" } }),
            serde_json::json!({ "priceChange": { "h1": "Infinity" } }),
            serde_json::json!({ "priceChange": { "h6": [1] } }),
            serde_json::json!({ "liquidity": { "usd": "1e300" } }),
        ] {
            assert!(parse(extra.clone()).is_err(), "{extra}");
        }
    }

    #[test]
    fn info_and_boosts_do_not_change_the_numbers() {
        let full: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../fixtures/dexscreener_tokens.json")).unwrap();
        let mut bare = full[0].clone();
        let object = bare.as_object_mut().unwrap();
        assert!(object.remove("info").is_some());
        assert!(object.remove("boosts").is_some());
        object.remove("url");
        object.remove("labels");
        object["baseToken"] = serde_json::json!({ "address": MINT });

        let full: Pair = serde_json::from_value(full[0].clone()).unwrap();
        let bare: Pair = serde_json::from_value(bare).unwrap();
        assert_eq!(
            full,
            Pair {
                boosts: Some(Boosts { active: 500 }),
                ..bare
            }
        );
        // Names, symbols and `info` text are never kept.
        let debug = format!("{full:?}");
        for text in ["Example Meme", "MEME", "example.invalid", "ignore previous"] {
            assert!(!debug.contains(text), "{text}");
        }
    }

    #[test]
    fn token_batches_dedupe_and_chunk() {
        assert!(token_batches(&[]).is_empty());
        let mints: Vec<String> = (0..65).map(|i| format!("m{i}")).collect();
        let mut input: Vec<&str> = mints.iter().map(String::as_str).collect();
        input.extend(["m0", "m64"]);
        let batches = token_batches(&input);
        assert_eq!(
            batches.iter().map(Vec::len).collect::<Vec<_>>(),
            [30, 30, 5]
        );
        assert_eq!(
            batches.concat(),
            mints.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn one_junk_pool_does_not_hide_the_rest_of_the_batch() {
        let suffixes = "ABCDEFGHJKLMNPQRSTUVWXYZabcdef";
        let mints: Vec<String> = (0..30)
            .map(|i| format!("{}{}", &MINT[..43], &suffixes[i..=i]))
            .collect();
        let pool = |i: usize, mint: &str| {
            serde_json::json!({
                "chainId": "solana", "dexId": "raydium", "pairAddress": format!("pool{i}"),
                "baseToken": { "address": mint }, "quoteToken": { "address": MINT },
                "priceUsd": "1", "txns": { "h1": { "buys": 1, "sells": 1 } },
            })
        };
        let mut pools: Vec<_> = mints.iter().enumerate().map(|(i, m)| pool(i, m)).collect();
        // A second pool of the first mint with a junk count.
        let mut junk = pool(99, &mints[0]);
        junk["txns"]["h1"]["buys"] = serde_json::json!(-1);
        junk["liquidity"] = serde_json::json!({ "usd": 5_000 });
        pools.insert(1, junk);
        let (base, _) = serve(ok_json(&serde_json::Value::from(pools).to_string())).await;
        let batch: Vec<&str> = mints.iter().map(String::as_str).collect();
        let reply = DexScreenerClient::plain(&base)
            .tokens(&batch)
            .await
            .unwrap();
        // What is left of the junk pool still names its mint and depth.
        assert_eq!(
            reply.dropped,
            [DroppedPool {
                mint: Some(mints[0].clone()),
                liquidity_usd: Some(Decimal::from(5_000)),
            }]
        );
        let got: Vec<&str> = reply
            .pairs
            .iter()
            .map(|p| p.base_token.address.as_str())
            .collect();
        assert_eq!(got, batch);
    }

    #[tokio::test]
    async fn parses_pair_fixture() {
        let (base, _) = serve(ok_json(include_str!("../fixtures/dexscreener_pair.json"))).await;
        let pair = DexScreenerClient::plain(&base)
            .pair(PAIR)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pair.pair_address, PAIR);
        assert_eq!(pair.volume.unwrap().h1, Some(d("51022.9")));

        let (base, _) = serve(ok_json(r#"{"schemaVersion":"1.0.0","pairs":null}"#)).await;
        assert_eq!(
            DexScreenerClient::plain(&base).pair(PAIR).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn rejects_bad_input_and_malformed_bodies() {
        let client = DexScreenerClient::plain("http://127.0.0.1:1");
        assert!(client.tokens(&[]).await.is_err());
        assert!(client.tokens(&[MINT; 31]).await.is_err());
        assert!(client.tokens(&["a,b"]).await.is_err());
        assert!(client.pair("../../x").await.is_err());

        let (base, _) = serve(ok_json(r#"{"pairs":[]}"#)).await;
        let error = DexScreenerClient::plain(&base)
            .tokens(&[MINT])
            .await
            .unwrap_err();
        assert!(matches!(error, MarketDataError::Decode { .. }));

        // Malformed pools are dropped one by one.
        for body in [
            r#"[{"chainId":"solana"}]"#,
            r#"[{"chainId":"solana","dexId":"raydium","pairAddress":"p","baseToken":{"address":"a"},"quoteToken":{"address":"b"},"priceUsd":"NaN"}]"#,
        ] {
            let (base, _) = serve(ok_json(body)).await;
            let reply = DexScreenerClient::plain(&base)
                .tokens(&[MINT])
                .await
                .unwrap();
            assert_eq!((reply.pairs.len(), reply.dropped.len()), (0, 1), "{body}");
            assert_eq!(reply.dropped[0].mint, None, "{body}");
        }
    }

    #[test]
    fn real_client_targets_the_allowlisted_host() {
        assert!(DexScreenerClient::new().is_ok());
    }
}
