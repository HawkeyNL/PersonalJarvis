//! The rug checks of the paper loop, on top of [`jarvis_onchain::rug`]:
//! the entry rejects for a mint that passed the hard filters, and the
//! per-tick checks of held positions. Every provider call is bounded by a
//! deadline the tick passes in; one that does not finish in time counts as
//! not read.
//!
//! Only a mint without a pump.fun bonding curve ([`Creator::NotPump`], such
//! as an older watchlist token) skips the creator checks. A pump.fun coin
//! whose creator cannot be told, a launch that cannot be judged and every
//! failed read reject as `data_unavailable`.
//!
//! Held positions are quoted least recently quoted first, so a tight
//! deadline still reaches each of them within a few ticks; no route on
//! [`rug::NO_ROUTE_TICKS`] quotes in a row forces the position out. The
//! creator's balance is read again every [`CREATOR_RECHECK`]: two calls,
//! one per RPC provider, per held mint.
// ponytail: kept in memory only. After a restart the creator's balance at
// entry is taken from the first read, so a sale while Core was down is
// missed; store it with the trip if that matters.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;

use jarvis_market_data::launch::{Creator, Launch};
use jarvis_onchain::paper::Mark;
use jarvis_onchain::rug::{self, Bundle, CreatorHolding, RugTrigger};
use rust_decimal::Decimal;
use time::{Duration, OffsetDateTime};
use tokio::time::Instant;

use super::store::Trip;
use super::{position, MarketSource};

/// A held mint's creator is read again at most this often.
pub const CREATOR_RECHECK: Duration = Duration::minutes(5);
/// A launch that could not be judged is walked again after this; a
/// definite verdict is kept for good.
pub const BUNDLE_RETRY: Duration = Duration::hours(6);

/// What the task remembers between ticks.
#[derive(Default)]
pub struct RugState {
    /// Per mint: supply and decimals, read once; the creator, read until
    /// known; and the creator's last read balance.
    mints: HashMap<String, MintRug>,
    /// Per mint: the bundle verdict and when it was reached.
    bundles: HashMap<String, (Bundle, OffsetDateTime)>,
    /// Per held trip.
    watches: HashMap<String, Watch>,
}

struct MintRug {
    launch: Launch,
    creator: Option<Creator>,
    creator_amount: Option<u64>,
}

#[derive(Default)]
struct Watch {
    creator_at_entry: Option<u64>,
    creator_now: Option<u64>,
    checked_at: Option<OffsetDateTime>,
    no_route_ticks: u32,
    quoted_at: Option<OffsetDateTime>,
}

/// The rug check of one held position this tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Held {
    pub trigger: Option<RugTrigger>,
    pub quote: Quote,
}

/// This tick's quote for selling a whole held position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Quote {
    /// What the sale returns before slippage and fees, in USD.
    Usd(Decimal),
    /// No route: the position is worth nothing right now.
    NoRoute,
    /// Not quoted: no mint data, a provider error or no time left.
    Unknown,
}

/// `future`'s output if it finishes before `deadline`. Past the deadline it
/// is never polled, so no provider call starts (and no pacing slot is
/// taken) once the time is up.
async fn by<T>(deadline: Instant, future: impl Future<Output = T>) -> Option<T> {
    if Instant::now() >= deadline {
        return None;
    }
    tokio::time::timeout_at(deadline, future).await.ok()
}

/// `tokens` in raw units, rounded down; `None` for nothing or too much.
fn raw_amount(tokens: Decimal, decimals: u8) -> Option<u64> {
    let scale = Decimal::from(10u64.checked_pow(u32::from(decimals))?);
    u64::try_from(tokens.checked_mul(scale)?.floor())
        .ok()
        .filter(|amount| *amount > 0)
}

impl RugState {
    /// The mint's data: supply and decimals read once, the creator read
    /// until known. `None` when supply and decimals are not known.
    async fn mint_rug(
        &mut self,
        source: &dyn MarketSource,
        mint: &str,
        deadline: Instant,
    ) -> Option<&mut MintRug> {
        if !self.mints.contains_key(mint) {
            let launch = match by(deadline, source.launch(mint)).await? {
                Ok(launch) => launch,
                Err(error) => {
                    tracing::warn!(%error, %mint, "memecoin paper: mint not read");
                    return None;
                }
            };
            self.mints.insert(
                mint.to_owned(),
                MintRug {
                    launch,
                    creator: None,
                    creator_amount: None,
                },
            );
        }
        let known = self.mints.get_mut(mint)?;
        if known.creator.is_none() {
            match by(deadline, source.creator(mint)).await {
                Some(Ok(creator)) => known.creator = Some(creator),
                Some(Err(error)) => {
                    tracing::warn!(%error, %mint, "memecoin paper: mint creator not read")
                }
                None => {}
            }
        }
        Some(known)
    }

    /// Why `mint`, which passed the hard filters, is rejected as a possible
    /// rug; `None` lets it through.
    pub async fn entry_reject(
        &mut self,
        source: &dyn MarketSource,
        mint: &str,
        bundle_check: bool,
        now: OffsetDateTime,
        deadline: Instant,
    ) -> Option<&'static str> {
        let Some(known) = self.mint_rug(source, mint, deadline).await else {
            return Some("data_unavailable");
        };
        let supply = known.launch.supply;
        match known.creator.clone() {
            None | Some(Creator::Unresolvable) => return Some("data_unavailable"),
            Some(Creator::NotPump) => {}
            Some(Creator::Wallet(creator)) => {
                let amount = match by(deadline, source.owner_balance(&creator, mint)).await {
                    Some(Ok(amount)) => amount,
                    Some(Err(error)) => {
                        tracing::warn!(%error, %mint, "memecoin paper: creator balance not read");
                        return Some("data_unavailable");
                    }
                    None => return Some("data_unavailable"),
                };
                let before = known.creator_amount.replace(amount);
                if rug::creator_holds_too_much(amount, supply) {
                    return Some("creator_holds_too_much");
                }
                let sold = before.is_some_and(|at_entry| {
                    CreatorHolding {
                        at_entry,
                        now: amount,
                        supply,
                    }
                    .sold()
                });
                if sold {
                    return Some("creator_selling");
                }
            }
        }
        if bundle_check {
            match self.bundle(source, mint, supply, now, deadline).await {
                Bundle::Bundled => return Some("bundled_launch"),
                Bundle::Unknown => return Some("data_unavailable"),
                Bundle::NotBundled => {}
            }
        }
        None
    }

    /// Whether `mint`'s launch was bundled. A definite verdict is kept for
    /// good, an unknown one for [`BUNDLE_RETRY`]; a failed read is not kept.
    async fn bundle(
        &mut self,
        source: &dyn MarketSource,
        mint: &str,
        supply: u64,
        now: OffsetDateTime,
        deadline: Instant,
    ) -> Bundle {
        if let Some((verdict, at)) = self.bundles.get(mint) {
            if *verdict != Bundle::Unknown || now - *at < BUNDLE_RETRY {
                return *verdict;
            }
        }
        let verdict = match by(deadline, source.launch_buys(mint)).await {
            Some(Ok(Some(launch))) => rug::bundle(&launch.buys, launch.first_slot, supply),
            Some(Ok(None)) => Bundle::Unknown,
            Some(Err(error)) => {
                tracing::warn!(%error, %mint, "memecoin paper: launch not read");
                return Bundle::Unknown;
            }
            None => return Bundle::Unknown,
        };
        self.bundles.insert(mint.to_owned(), (verdict, now));
        verdict
    }

    /// Check each held position that is not stuck and return its rug
    /// trigger and quote by trip id. The liquidity floor always applies;
    /// the sale is quoted when the mint's decimals are known, and the
    /// creator is read again when due and is a wallet.
    pub async fn held(
        &mut self,
        source: &dyn MarketSource,
        held: &[Trip],
        marks: &BTreeMap<String, Mark>,
        floor_bps: u32,
        now: OffsetDateTime,
        deadline: Instant,
    ) -> HashMap<String, Held> {
        let mut checked = HashMap::new();
        for trip in self.quote_order(held) {
            let mint = trip.mint.as_str();
            self.mint_rug(source, mint, deadline).await;
            let mut known = self.mints.get_mut(mint);
            let watch = self
                .watches
                .entry(trip.id.clone())
                .or_insert_with(|| Watch {
                    creator_at_entry: known.as_ref().and_then(|k| k.creator_amount),
                    ..Watch::default()
                });
            let mut quote = Quote::Unknown;
            let amount = known
                .as_ref()
                .and_then(|k| raw_amount(trip.tokens, k.launch.decimals));
            if let Some(amount) = amount {
                match by(deadline, source.sell_quote(mint, amount)).await {
                    Some(Ok(Some(usd))) => {
                        watch.no_route_ticks = 0;
                        quote = Quote::Usd(usd);
                    }
                    Some(Ok(None)) => {
                        watch.no_route_ticks = watch.no_route_ticks.saturating_add(1);
                        quote = Quote::NoRoute;
                    }
                    Some(Err(error)) => {
                        tracing::warn!(%error, %mint, "memecoin paper: held position not quoted")
                    }
                    None => {}
                }
                if quote != Quote::Unknown {
                    watch.quoted_at = Some(now);
                }
            }
            let mut holding = None;
            if let Some(known) = known.as_mut() {
                if let Some(Creator::Wallet(creator)) = &known.creator {
                    if watch
                        .checked_at
                        .is_none_or(|at| now - at >= CREATOR_RECHECK)
                    {
                        match by(deadline, source.owner_balance(creator, mint)).await {
                            Some(Ok(amount)) => {
                                watch.checked_at = Some(now);
                                watch.creator_at_entry.get_or_insert(amount);
                                watch.creator_now = Some(amount);
                                known.creator_amount = Some(amount);
                            }
                            Some(Err(error)) => tracing::warn!(
                                %error, %mint, "memecoin paper: creator balance not read"
                            ),
                            None => {}
                        }
                    }
                    holding =
                        watch
                            .creator_at_entry
                            .zip(watch.creator_now)
                            .map(|(at_entry, now)| CreatorHolding {
                                at_entry,
                                now,
                                supply: known.launch.supply,
                            });
                }
            }
            let trigger = rug::held_trigger(
                &position(trip),
                marks.get(mint).map(|m| m.liquidity_usd),
                floor_bps,
                holding,
                watch.no_route_ticks,
            );
            checked.insert(trip.id.clone(), Held { trigger, quote });
        }
        checked
    }

    /// The held trips that are not stuck, least recently quoted first.
    fn quote_order<'t>(&self, held: &'t [Trip]) -> Vec<&'t Trip> {
        let mut trips: Vec<&Trip> = held
            .iter()
            .filter(|t| t.close.is_none() && !t.stuck)
            .collect();
        trips.sort_by_key(|t| self.watches.get(&t.id).and_then(|w| w.quoted_at));
        trips
    }

    /// Forget mints `keep` does not name and trips no longer held.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool, held: &HashSet<&str>) {
        self.mints.retain(|mint, _| keep(mint));
        self.bundles.retain(|mint, _| keep(mint));
        self.watches.retain(|trip, _| held.contains(trip.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use jarvis_market_data::dexscreener::Pair;
    use jarvis_market_data::launch::LaunchBuys;
    use jarvis_market_data::MarketDataError;
    use jarvis_onchain::rug::LaunchBuy;
    use jarvis_onchain::types::TokenSnapshot;

    use super::*;

    const MINT: &str = "So11111111111111111111111111111111111111112";
    const CREATOR: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
    const SUPPLY: u64 = 1_000_000_000;

    fn d(value: &str) -> Decimal {
        Decimal::from_str(value).unwrap()
    }

    /// Scripted rug data; counts the calls of each kind.
    struct RugMarket {
        /// `None`: the creator read fails.
        creator: Option<Creator>,
        launch_fails: bool,
        /// The mint read never finishes in time.
        slow: bool,
        balances: Mutex<Vec<u64>>,
        buys: Option<Vec<LaunchBuy>>,
        /// `None`: no route.
        quote: Option<Decimal>,
        calls: Mutex<HashMap<&'static str, usize>>,
    }

    impl RugMarket {
        fn count(&self, kind: &'static str) {
            *self.calls.lock().unwrap().entry(kind).or_default() += 1;
        }

        fn calls(&self, kind: &str) -> usize {
            self.calls.lock().unwrap().get(kind).copied().unwrap_or(0)
        }
    }

    #[async_trait]
    impl MarketSource for RugMarket {
        async fn pairs(&self, _: &[&str]) -> Result<Vec<Pair>, MarketDataError> {
            Ok(Vec::new())
        }

        async fn entry_snapshot(
            &self,
            _: &Pair,
            _: Decimal,
            _: OffsetDateTime,
        ) -> Result<TokenSnapshot, MarketDataError> {
            Err(MarketDataError::NotFound("snapshot"))
        }

        async fn launch(&self, mint: &str) -> Result<Launch, MarketDataError> {
            assert_eq!(mint, MINT);
            self.count("launch");
            if self.slow {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
            if self.launch_fails {
                return Err(MarketDataError::ProviderDisagreement("mint account"));
            }
            Ok(Launch {
                supply: SUPPLY,
                decimals: 6,
            })
        }

        async fn creator(&self, _: &str) -> Result<Creator, MarketDataError> {
            self.count("creator");
            self.creator
                .clone()
                .ok_or(MarketDataError::ProviderDisagreement("bonding curve"))
        }

        async fn owner_balance(&self, owner: &str, mint: &str) -> Result<u64, MarketDataError> {
            assert_eq!((owner, mint), (CREATOR, MINT));
            self.count("balance");
            let mut balances = self.balances.lock().unwrap();
            match balances.len() {
                0 => Err(MarketDataError::ProviderDisagreement("owner balance")),
                1 => Ok(balances[0]),
                _ => Ok(balances.remove(0)),
            }
        }

        async fn launch_buys(&self, _: &str) -> Result<Option<LaunchBuys>, MarketDataError> {
            self.count("buys");
            Ok(self.buys.clone().map(|buys| LaunchBuys {
                first_slot: 100,
                buys,
            }))
        }

        async fn sell_quote(
            &self,
            mint: &str,
            amount: u64,
        ) -> Result<Option<Decimal>, MarketDataError> {
            assert_eq!((mint, amount), (MINT, 40_000_000_000));
            self.count("quote");
            Ok(self.quote)
        }
    }

    fn later() -> Instant {
        Instant::now() + std::time::Duration::from_secs(5)
    }

    fn market(balances: &[u64]) -> RugMarket {
        RugMarket {
            creator: Some(Creator::Wallet(CREATOR.to_owned())),
            launch_fails: false,
            slow: false,
            balances: Mutex::new(balances.to_vec()),
            buys: None,
            quote: Some(d("39.5")),
            calls: Mutex::new(HashMap::new()),
        }
    }

    fn with_creator(creator: Option<Creator>) -> RugMarket {
        RugMarket {
            creator,
            ..market(&[0])
        }
    }

    async fn entry(
        state: &mut RugState,
        source: &RugMarket,
        bundle_check: bool,
    ) -> Option<&'static str> {
        state
            .entry_reject(
                source,
                MINT,
                bundle_check,
                OffsetDateTime::now_utc(),
                later(),
            )
            .await
    }

    #[tokio::test]
    async fn the_creator_may_hold_five_percent_and_must_not_be_selling() {
        let mut state = RugState::default();
        let source = market(&[50_000_000]);
        assert_eq!(entry(&mut state, &source, false).await, None);
        let mut fresh = RugState::default();
        assert_eq!(
            entry(&mut fresh, &market(&[50_000_001]), false).await,
            Some("creator_holds_too_much")
        );
        // The mint and its creator are read once, the balance every time.
        let source = market(&[30_000_000]);
        assert_eq!(
            entry(&mut state, &source, false).await,
            Some("creator_selling")
        );
        assert_eq!((source.calls("launch"), source.calls("creator")), (0, 0));
        assert_eq!(source.calls("balance"), 1);
        assert_eq!(source.calls("buys"), 0, "the bundle check is opt-in");
    }

    #[tokio::test]
    async fn only_a_mint_without_a_bonding_curve_skips_the_creator_checks() {
        let not_pump = with_creator(Some(Creator::NotPump));
        let mut state = RugState::default();
        assert_eq!(entry(&mut state, &not_pump, false).await, None);
        assert_eq!(not_pump.calls("balance"), 0);

        // A pump.fun coin whose creator is a PDA, or a creator read that
        // fails, rejects; a failed read is tried again.
        let unresolvable = with_creator(Some(Creator::Unresolvable));
        let mut state = RugState::default();
        assert_eq!(
            entry(&mut state, &unresolvable, false).await,
            Some("data_unavailable")
        );
        let unread = with_creator(None);
        let mut state = RugState::default();
        for _ in 0..2 {
            assert_eq!(
                entry(&mut state, &unread, false).await,
                Some("data_unavailable")
            );
        }
        assert_eq!(unread.calls("creator"), 2);

        let broken = RugMarket {
            launch_fails: true,
            ..market(&[0])
        };
        let mut state = RugState::default();
        assert_eq!(
            entry(&mut state, &broken, false).await,
            Some("data_unavailable")
        );
        let no_balance = market(&[]);
        let mut state = RugState::default();
        assert_eq!(
            entry(&mut state, &no_balance, false).await,
            Some("data_unavailable")
        );
        // A read that misses the deadline rejects.
        let slow = RugMarket {
            slow: true,
            ..market(&[0])
        };
        let soon = Instant::now() + std::time::Duration::from_millis(10);
        let mut state = RugState::default();
        assert_eq!(
            state
                .entry_reject(&slow, MINT, false, OffsetDateTime::now_utc(), soon)
                .await,
            Some("data_unavailable")
        );
    }

    #[tokio::test]
    async fn bundled_launches_reject_and_unknown_ones_are_retried_later() {
        let buy = |signer: &str| LaunchBuy {
            signer: signer.to_owned(),
            slot: 100,
            amount: 70_000_000,
        };
        let bundled = RugMarket {
            buys: Some(vec![buy("A"), buy("B"), buy("C")]),
            ..market(&[0])
        };
        let mut state = RugState::default();
        for _ in 0..2 {
            assert_eq!(
                entry(&mut state, &bundled, true).await,
                Some("bundled_launch")
            );
        }
        assert_eq!(bundled.calls("buys"), 1, "kept for good");

        let fair = RugMarket {
            buys: Some(vec![buy("A"), buy("B")]),
            ..market(&[0])
        };
        let mut state = RugState::default();
        assert_eq!(entry(&mut state, &fair, true).await, None);

        // Out of reach: missing data, not bundled, and walked again only
        // after BUNDLE_RETRY.
        let out_of_reach = market(&[0]);
        let mut state = RugState::default();
        let t0 = OffsetDateTime::now_utc();
        for at in [t0, t0 + BUNDLE_RETRY - Duration::seconds(1)] {
            let reject = state
                .entry_reject(&out_of_reach, MINT, true, at, later())
                .await;
            assert_eq!(reject, Some("data_unavailable"));
        }
        assert_eq!(out_of_reach.calls("buys"), 1);
        let reject = state
            .entry_reject(&out_of_reach, MINT, true, t0 + BUNDLE_RETRY, later())
            .await;
        assert_eq!(reject, Some("data_unavailable"));
        assert_eq!(out_of_reach.calls("buys"), 2);
    }

    fn trip() -> Trip {
        Trip {
            id: "trip".into(),
            mint: MINT.into(),
            strategy_version: 3,
            tokens: d("40000"),
            cost_usd: d("40"),
            entry_liquidity_usd: d("200000"),
            opened_at: OffsetDateTime::now_utc(),
            exit_failures: 0,
            stuck: false,
            peak_value_usd: None,
            close: None,
        }
    }

    fn marks(liquidity: &str) -> BTreeMap<String, Mark> {
        BTreeMap::from([(
            MINT.to_owned(),
            Mark {
                price_usd: d("0.001"),
                liquidity_usd: d(liquidity),
            },
        )])
    }

    async fn check_trip(
        state: &mut RugState,
        source: &RugMarket,
        trip: Trip,
        liquidity: &str,
        now: OffsetDateTime,
    ) -> HashMap<String, Held> {
        state
            .held(source, &[trip], &marks(liquidity), 5_000, now, later())
            .await
    }

    async fn check(
        state: &mut RugState,
        source: &RugMarket,
        liquidity: &str,
        now: OffsetDateTime,
    ) -> Held {
        check_trip(state, source, trip(), liquidity, now).await["trip"]
    }

    #[tokio::test]
    async fn a_creator_sale_since_entry_forces_the_exit_read_every_five_minutes() {
        let mut state = RugState::default();
        // Entry saw 40M; then 30_000_001 (under 1% sold), then 30M (1%).
        let source = market(&[40_000_000, 30_000_001, 30_000_000]);
        assert_eq!(entry(&mut state, &source, false).await, None);
        let t0 = OffsetDateTime::now_utc();
        let first = check(&mut state, &source, "200000", t0).await;
        assert_eq!(first.trigger, None);
        assert_eq!(first.quote, Quote::Usd(d("39.5")));
        // Not due again within five minutes.
        let soon = check(&mut state, &source, "200000", t0 + Duration::minutes(4)).await;
        assert_eq!(soon.trigger, None);
        assert_eq!(source.calls("balance"), 2);
        let due = check(&mut state, &source, "200000", t0 + CREATOR_RECHECK).await;
        assert_eq!(due.trigger, Some(RugTrigger::CreatorSold));
        assert_eq!(source.calls("balance"), 3);
        assert_eq!(source.calls("quote"), 3, "quoted every tick");
    }

    #[tokio::test]
    async fn no_route_twice_in_a_row_or_the_liquidity_floor_forces_the_exit() {
        let mut state = RugState::default();
        let source = RugMarket {
            quote: None,
            ..market(&[0])
        };
        let t0 = OffsetDateTime::now_utc();
        let once = check(&mut state, &source, "200000", t0).await;
        assert_eq!((once.trigger, once.quote), (None, Quote::NoRoute));
        let twice = check(&mut state, &source, "200000", t0).await;
        assert_eq!(twice.trigger, Some(RugTrigger::NoSellRoute));

        // A route resets the count.
        let routed = market(&[0]);
        assert_eq!(check(&mut state, &routed, "200000", t0).await.trigger, None);
        assert_eq!(check(&mut state, &source, "200000", t0).await.trigger, None);

        let mut state = RugState::default();
        assert_eq!(
            check(&mut state, &routed, "100000", t0).await.trigger,
            Some(RugTrigger::LiquidityDrop)
        );
        assert_eq!(
            check(&mut state, &routed, "100000.01", t0).await.trigger,
            None
        );
    }

    #[tokio::test]
    async fn no_provider_call_starts_after_the_deadline() {
        let source = market(&[0]);
        let past = Instant::now();
        let now = OffsetDateTime::now_utc();
        let mut state = RugState::default();
        let held = state
            .held(&source, &[trip()], &marks("100000"), 5_000, now, past)
            .await;
        // Nothing read, nothing quoted, but the floor still applies.
        assert_eq!(
            held["trip"],
            Held {
                trigger: Some(RugTrigger::LiquidityDrop),
                quote: Quote::Unknown
            }
        );
        let reject = state.entry_reject(&source, MINT, true, now, past).await;
        assert_eq!(reject, Some("data_unavailable"));
        assert!(source.calls.lock().unwrap().is_empty());

        // With the mint known, the quote and the creator are skipped too.
        let mut state = RugState::default();
        assert_eq!(entry(&mut state, &source, false).await, None);
        let before = source.calls.lock().unwrap().clone();
        state
            .held(&source, &[trip()], &marks("200000"), 5_000, now, past)
            .await;
        assert_eq!(*source.calls.lock().unwrap(), before);
    }

    #[tokio::test]
    async fn stuck_positions_are_left_out_and_unread_ones_keep_the_floor() {
        let mut state = RugState::default();
        let source = market(&[0]);
        let mut stuck = trip();
        stuck.stuck = true;
        let now = OffsetDateTime::now_utc();
        assert!(check_trip(&mut state, &source, stuck, "1", now)
            .await
            .is_empty());
        // The mint cannot be read: not quoted, but the floor applies.
        let broken = RugMarket {
            launch_fails: true,
            ..market(&[0])
        };
        let held = check_trip(&mut state, &broken, trip(), "1", now).await;
        assert_eq!(
            held["trip"],
            Held {
                trigger: Some(RugTrigger::LiquidityDrop),
                quote: Quote::Unknown
            }
        );
        assert_eq!(broken.calls("quote"), 0);
        // A creator that cannot be read keeps the quote and its no-route count.
        let unread = RugMarket {
            quote: None,
            ..with_creator(None)
        };
        let mut state = RugState::default();
        for _ in 0..2 {
            check_trip(&mut state, &unread, trip(), "200000", now).await;
        }
        assert_eq!(
            check(&mut state, &unread, "200000", now).await.trigger,
            Some(RugTrigger::NoSellRoute)
        );

        state.retain(|_| false, &HashSet::new());
        assert!(state.mints.is_empty() && state.watches.is_empty());
    }

    #[tokio::test]
    async fn the_least_recently_quoted_position_goes_first() {
        let mut state = RugState::default();
        let mut other = trip();
        other.id = "other".into();
        let held = [trip(), other];
        let order = |state: &RugState| -> Vec<String> {
            state
                .quote_order(&held)
                .iter()
                .map(|t| t.id.clone())
                .collect()
        };
        assert_eq!(order(&state), ["trip", "other"]);
        let now = OffsetDateTime::now_utc();
        check_trip(&mut state, &market(&[0]), trip(), "200000", now).await;
        assert_eq!(order(&state), ["other", "trip"]);
        // An unquoted check does not move a position back.
        let mut stuck_quote = RugState::default();
        let broken = RugMarket {
            launch_fails: true,
            ..market(&[0])
        };
        check_trip(&mut stuck_quote, &broken, trip(), "200000", now).await;
        assert_eq!(order(&stuck_quote), ["trip", "other"]);
    }
}
