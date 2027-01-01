use std::str::FromStr;

use jarvis_signal_template::{Action, EntryPrice, Intent, Side as SignalSide};
use jarvis_weex::math::{client_order_id, SymbolRules};
use jarvis_weex::{ClientOrderId, PositionSide, Symbol, TimeInForce};
use rust_decimal::Decimal;

use super::*;

const NOW: u64 = 1_800_000_000_000;
const EXPIRES: u64 = NOW + 86_400_000;
const KEY: &str = "chat:100:200";
const CHANNEL: &str = "chan-a";

fn d(text: &str) -> Decimal {
    Decimal::from_str(text).unwrap()
}

fn rules() -> SymbolRules {
    SymbolRules {
        symbol: Symbol::new("BTCUSDT").unwrap(),
        price_precision: 1,
        quantity_precision: 4,
        min_order_size: d("0.0001"),
        max_order_size: d("100"),
        max_position_size: Some(d("1000")),
        max_leverage: 100,
        taker_fee: d("0.0006"),
    }
}

fn mandate() -> Mandate {
    Mandate::with_defaults(
        Environment::Simulation,
        EXPIRES,
        vec!["BTCUSDT".into(), "ETHUSDT".into()],
    )
}

fn state() -> RiskState {
    RiskState {
        halted: false,
        realized_pnl_today: Decimal::ZERO,
        realized_pnl_week: Decimal::ZERO,
        open_trades: Vec::new(),
        trades_today: 0,
        consecutive_losses: 0,
        last_loss_at_ms: None,
        equity: d("10000"),
        available_balance: d("10000"),
    }
}

fn market(bid: &str, ask: &str) -> Market {
    Market {
        environment: jarvis_weex::Environment::Simulation,
        rules: Some(rules()),
        quote: Quote {
            bid: d(bid),
            ask: d(ask),
        },
        taker_fee: d("0.0005"),
        maintenance_margin_pct: None,
    }
}

fn signal(side: SignalSide, entry: EntryPrice, sl: &str, tps: &[&str]) -> Signal {
    Signal {
        key: KEY.into(),
        channel: CHANNEL.into(),
        posted_at_ms: NOW - 1_000,
        intent: Intent {
            instrument: "BTCUSDT".into(),
            side,
            entry,
            sl: d(sl),
            tps: tps.iter().map(|tp| d(tp)).collect(),
        },
    }
}

fn range(low: &str, high: &str) -> EntryPrice {
    EntryPrice::Range {
        low: d(low),
        high: d(high),
    }
}

fn long_range() -> Signal {
    signal(
        SignalSide::Buy,
        range("49800", "50100"),
        "49000",
        &["51000", "52000"],
    )
}

fn short_range() -> Signal {
    signal(
        SignalSide::Sell,
        range("49900", "50200"),
        "51000",
        &["49000", "48000"],
    )
}

fn with_mode(mode: EntryMode) -> Mandate {
    let mut m = mandate();
    m.strategy.entry_mode = mode;
    m
}

fn trade(symbol: &str, channel: &str, open_risk: &str) -> Trade {
    Trade {
        symbol: Symbol::new(symbol).unwrap(),
        channel: channel.into(),
        side: PositionSide::Long,
        entry: d("50000"),
        sl: d("49000"),
        quantity: d("0.1"),
        open_risk: d(open_risk),
        position_id: Some(77),
        pending_entries: vec![ClientOrderId::new("jc-pending").unwrap()],
        sl_order_ids: vec![501],
        tp_order_ids: vec![601],
    }
}

/// (time in force, price, client order id leg name) of every leg.
fn legs(plan: &EntryPlan) -> Vec<(TimeInForce, Decimal, ClientOrderId)> {
    plan.legs
        .iter()
        .map(|leg| {
            (
                leg.time_in_force.unwrap(),
                leg.price.unwrap(),
                leg.new_client_order_id.clone(),
            )
        })
        .collect()
}

fn gtc(price: &str, leg: &str) -> (TimeInForce, Decimal, ClientOrderId) {
    (TimeInForce::Gtc, d(price), client_order_id(KEY, leg))
}

fn ioc(price: &str) -> (TimeInForce, Decimal, ClientOrderId) {
    (TimeInForce::Ioc, d(price), client_order_id(KEY, "market"))
}

// ---- mandate ----

#[test]
fn default_mandate_is_valid_and_round_trips() {
    let m = mandate();
    m.validate().unwrap();
    assert_eq!(m.risk_per_trade_pct, d("1"));
    assert_eq!(m.sl_min_distance_pct, d("0.2"));
    assert_eq!(m.max_signal_age_ms, 60_000);
    let json = serde_json::to_string(&m).unwrap();
    assert_eq!(Mandate::from_json(&json).unwrap(), m);
    assert!(json.contains(r#""entry_mode":"split""#), "{json}");
}

#[test]
fn stop_slippage_defaults_to_100_bps_when_absent() {
    let m = mandate();
    assert_eq!(m.stop_slippage_bps, 100);
    let mut value = serde_json::to_value(&m).unwrap();
    value.as_object_mut().unwrap().remove("stop_slippage_bps");
    assert_eq!(Mandate::from_json(&value.to_string()).unwrap(), m);
    value["stop_slippage_bps"] = serde_json::json!(250);
    assert_eq!(
        Mandate::from_json(&value.to_string())
            .unwrap()
            .stop_slippage_bps,
        250
    );
}

#[test]
fn stop_slippage_is_budgeted_separately_from_the_entry_cap() {
    let s = signal(SignalSide::Buy, EntryPrice::Market, "49000", &["52000"]);
    let plan_with = |stop_bps: u32| {
        let mut m = mandate();
        m.stop_slippage_bps = stop_bps;
        evaluate_entry(&m, &state(), &s, &market("49999.9", "50000"), NOW).unwrap()
    };
    let (normal, wide) = (plan_with(100), plan_with(500));
    // The entry cap still comes from slippage_bps (30 bps).
    assert_eq!(legs(&normal), vec![ioc("50150")]);
    assert_eq!(legs(&wide), vec![ioc("50150")]);
    assert!(wide.legs[0].quantity < normal.legs[0].quantity);
    // The stop triggers on the last trade price.
    assert_eq!(
        normal.legs[0].sl_working_type,
        Some(jarvis_weex::WorkingType::ContractPrice)
    );
    // Worst case with a 500 bps stop fill: fill at the cap, exit 5 % under
    // the stop, the higher (symbol) taker fee on both sides.
    let (fill, exit, fee) = (d("50150"), d("49000") * d("0.95"), d("0.0006"));
    let worst = wide.legs[0].quantity * (fill - exit + fee * (fill + exit));
    assert!(worst <= d("100"), "{worst}");
}

#[test]
fn mandate_json_refuses_unknown_and_missing_fields() {
    let mut value = serde_json::to_value(mandate()).unwrap();
    value["max_withdrawal"] = serde_json::json!(1);
    assert!(Mandate::from_json(&value.to_string()).is_err());

    let mut value = serde_json::to_value(mandate()).unwrap();
    value["strategy"]["extra"] = serde_json::json!(true);
    assert!(Mandate::from_json(&value.to_string()).is_err());

    let mut value = serde_json::to_value(mandate()).unwrap();
    value.as_object_mut().unwrap().remove("weekly_loss_pct");
    assert!(Mandate::from_json(&value.to_string()).is_err());

    let huge = " ".repeat(MAX_MANDATE_BYTES + 1);
    assert!(matches!(
        Mandate::from_json(&huge),
        Err(MandateError::TooLarge)
    ));
}

#[test]
fn mandate_ranges_are_enforced() {
    let cases: [fn(&mut Mandate); 28] = [
        |m| m.expires_at_ms = 0,
        |m| m.instruments.clear(),
        |m| m.instruments.push("btc-usdt".into()),
        |m| m.instruments.push("BTCUSDT".into()),
        |m| m.risk_per_trade_pct = Decimal::ZERO,
        |m| m.risk_per_trade_pct = d("5.01"),
        |m| m.daily_loss_pct = d("0.5"),
        |m| m.daily_loss_pct = d("21"),
        |m| m.weekly_loss_pct = d("2"),
        |m| m.weekly_loss_pct = d("100.01"),
        |m| {
            m.risk_per_trade_pct = d("0.5");
            m.daily_loss_pct = d("0.5");
            m.weekly_loss_pct = d("0.99");
        },
        |m| m.max_open_positions = 0,
        |m| m.max_trades_per_day = 101,
        |m| m.max_leverage = 21,
        |m| m.sl_min_distance_pct = d("10"),
        |m| m.sl_max_distance_pct = d("51"),
        |m| m.tp_max_distance_pct = Decimal::ZERO,
        |m| m.max_signal_age_ms = 0,
        |m| m.max_entry_deviation_bps = 0,
        |m| m.slippage_bps = 501,
        |m| m.stop_slippage_bps = 0,
        |m| m.stop_slippage_bps = 1001,
        |m| m.maintenance_margin_pct = Decimal::ZERO,
        |m| m.maintenance_margin_pct = d("10.1"),
        |m| m.cooldown_after_losses = 0,
        |m| m.strategy.tp_allocation_pct = vec![d("60"), d("50")],
        |m| m.strategy.tp_allocation_pct = vec![d("-1")],
        |m| m.strategy.tp_allocation_pct = vec![d("10"); 6],
    ];
    for mutate in cases {
        let mut m = mandate();
        mutate(&mut m);
        assert!(m.validate().is_err(), "{m:?}");
        assert_eq!(
            evaluate_entry(
                &m,
                &state(),
                &long_range(),
                &market("49999.9", "50000"),
                NOW
            )
            .unwrap_err(),
            Reject::InvalidMandate
        );
    }
}

// ---- every reject reason ----

struct Inputs {
    mandate: Mandate,
    state: RiskState,
    signal: Signal,
    market: Market,
    now: u64,
}

type Mutation = Box<dyn Fn(&mut Inputs)>;

fn baseline() -> Inputs {
    Inputs {
        mandate: mandate(),
        state: state(),
        signal: long_range(),
        market: market("49999.9", "50000"),
        now: NOW,
    }
}

fn run(mutate: impl Fn(&mut Inputs)) -> Result<EntryPlan, Reject> {
    let mut i = baseline();
    mutate(&mut i);
    evaluate_entry(&i.mandate, &i.state, &i.signal, &i.market, i.now)
}

#[test]
fn baseline_is_accepted() {
    let plan = run(|_| {}).unwrap();
    assert_eq!(plan.risk, d("100"));
    assert_eq!(plan.leverage, 5);
}

#[test]
fn every_reject_reason_is_reachable() {
    let cases: Vec<(Reject, Mutation)> = vec![
        (
            Reject::InvalidMandate,
            Box::new(|i| i.mandate.risk_per_trade_pct = Decimal::ZERO),
        ),
        (Reject::Halted, Box::new(|i| i.state.halted = true)),
        (Reject::Expired, Box::new(|i| i.now = EXPIRES)),
        (
            Reject::EnvironmentMismatch,
            Box::new(|i| i.market.environment = jarvis_weex::Environment::Production),
        ),
        (
            Reject::InvalidState,
            Box::new(|i| i.state.available_balance = d("-1")),
        ),
        (
            Reject::InvalidState,
            Box::new(|i| i.state.open_trades = vec![trade("ETHUSDT", "chan-b", "-1")]),
        ),
        (
            Reject::WeeklyLimit,
            Box::new(|i| i.state.realized_pnl_week = d("-1000")),
        ),
        (
            Reject::InvalidState,
            Box::new(|i| {
                i.state.equity = Decimal::ZERO;
                i.state.realized_pnl_week = d("-1000");
            }),
        ),
        (
            Reject::InstrumentNotAllowed,
            Box::new(|i| i.signal.intent.instrument = "SOLUSDT".into()),
        ),
        (
            Reject::SymbolRulesMissing,
            Box::new(|i| i.market.rules = None),
        ),
        (
            Reject::SymbolRulesMissing,
            Box::new(|i| i.signal.intent.instrument = "ETHUSDT".into()),
        ),
        (
            Reject::InvalidMarket,
            Box::new(|i| i.market.quote.ask = d("49999.8")),
        ),
        (
            Reject::InvalidMarket,
            Box::new(|i| i.market.quote.ask = d("50000.05")),
        ),
        (
            Reject::InvalidMarket,
            Box::new(|i| i.market.taker_fee = d("-0.1")),
        ),
        (
            Reject::InvalidMarket,
            Box::new(|i| i.market.maintenance_margin_pct = Some(d("100"))),
        ),
        (
            Reject::TooManyTakeProfits,
            Box::new(|i| {
                i.signal.intent.tps = ["51000", "51100", "51200", "51300", "51400", "51500"]
                    .map(d)
                    .to_vec()
            }),
        ),
        (
            Reject::InvalidLevels,
            Box::new(|i| i.signal.intent.entry = range("50100", "49800")),
        ),
        (
            Reject::InvalidLevels,
            Box::new(|i| i.signal.intent.entry = range("50000", "50000")),
        ),
        (
            Reject::SlMissing,
            Box::new(|i| i.signal.intent.sl = Decimal::ZERO),
        ),
        (
            Reject::SlWrongSide,
            Box::new(|i| {
                i.market.quote = Quote {
                    bid: d("48980"),
                    ask: d("48990"),
                }
            }),
        ),
        (
            Reject::SlDistance,
            Box::new(|i| i.signal.intent.sl = d("49950")),
        ),
        (
            Reject::SlDistance,
            Box::new(|i| i.signal.intent.sl = d("44000")),
        ),
        (
            Reject::TpDistance,
            Box::new(|i| i.signal.intent.tps = vec![d("80000")]),
        ),
        (
            Reject::TpDistance,
            Box::new(|i| {
                i.mandate.tp_max_distance_pct = Decimal::ONE_HUNDRED;
                i.signal.intent.tps = vec![Decimal::ZERO];
            }),
        ),
        (
            Reject::SignalTooOld,
            Box::new(|i| i.signal.posted_at_ms = NOW - 60_001),
        ),
        (
            Reject::SignalFromFuture,
            Box::new(|i| i.signal.posted_at_ms = NOW + MAX_CLOCK_SKEW_MS + 1),
        ),
        (
            Reject::EntryDeviation,
            Box::new(|i| i.signal.intent.entry = EntryPrice::Limit(d("49700"))),
        ),
        (
            Reject::EntryBeyondTp,
            Box::new(|i| {
                i.signal.intent.entry = EntryPrice::Market;
                i.signal.intent.tps = vec![d("50100")];
            }),
        ),
        (
            Reject::Leverage,
            Box::new(|i| i.market.rules.as_mut().unwrap().max_leverage = 0),
        ),
        (Reject::SizeBelowMin, Box::new(|i| i.state.equity = d("1"))),
        (
            Reject::SizeBelowMin,
            Box::new(|i| i.state.available_balance = Decimal::ZERO),
        ),
        (
            Reject::LiquidationBeforeSl,
            // Not even 1x keeps liquidation behind the stop.
            Box::new(|i| i.market.maintenance_margin_pct = Some(d("98"))),
        ),
        (
            Reject::OpenPositionsLimit,
            Box::new(|i| {
                i.state.open_trades = vec![
                    trade("ETHUSDT", "chan-a", "0"),
                    trade("ETHUSDT", "chan-b", "0"),
                    trade("BTCUSDT", "chan-b", "0"),
                ]
            }),
        ),
        (
            Reject::InstrumentAlreadyOpen,
            Box::new(|i| i.state.open_trades = vec![trade("BTCUSDT", CHANNEL, "0")]),
        ),
        // Same instrument and side from another channel.
        (
            Reject::InstrumentAlreadyOpen,
            Box::new(|i| i.state.open_trades = vec![trade("BTCUSDT", "chan-b", "0")]),
        ),
        (
            Reject::DailyBudget,
            Box::new(|i| i.state.realized_pnl_today = d("-250")),
        ),
        (
            Reject::TradesPerDay,
            Box::new(|i| i.state.trades_today = 10),
        ),
        (
            Reject::Cooldown,
            Box::new(|i| {
                i.state.consecutive_losses = 3;
                i.state.last_loss_at_ms = Some(NOW - 3_600_000);
            }),
        ),
        (
            Reject::Cooldown,
            Box::new(|i| i.state.consecutive_losses = 3),
        ),
        (
            Reject::WeeklyBudget,
            Box::new(|i| i.state.realized_pnl_week = d("-950")),
        ),
    ];
    for (expected, mutate) in cases {
        let got = run(&mutate).unwrap_err();
        assert_eq!(got, expected);
        assert_eq!(got.auto_disable(), expected == Reject::WeeklyLimit);
    }
}

#[test]
fn reasons_serialise_as_snake_case_codes() {
    assert_eq!(
        serde_json::to_string(&Reject::InstrumentAlreadyOpen).unwrap(),
        r#""instrument_already_open""#
    );
}

#[test]
fn halt_wins_over_every_later_check() {
    let err = run(|i| {
        i.state.halted = true;
        i.signal.intent.sl = Decimal::ZERO;
        i.state.trades_today = 99;
    })
    .unwrap_err();
    assert_eq!(err, Reject::Halted);
}

#[test]
fn weekly_breach_disables_even_when_today_is_over_budget_too() {
    let err = run(|i| {
        i.state.realized_pnl_today = d("-1100");
        i.state.realized_pnl_week = d("-1100");
    })
    .unwrap_err();
    assert_eq!(err, Reject::WeeklyLimit);
    assert!(err.auto_disable());
    assert!(weekly_limit_reached(&mandate(), &{
        let mut s = state();
        s.realized_pnl_week = d("-1000");
        s
    }));
    // A bad equity read is not a breach.
    assert!(!weekly_limit_reached(&mandate(), &{
        let mut s = state();
        s.equity = Decimal::ZERO;
        s.realized_pnl_week = d("-1000");
        s
    }));
}

#[test]
fn a_weekly_limit_of_100_leaves_the_others_in_place() {
    let whole = |i: &mut Inputs| i.mandate.weekly_loss_pct = Decimal::ONE_HUNDRED;
    assert!(run(|i| {
        whole(i);
        i.state.realized_pnl_week = d("-5000");
    })
    .is_ok());
    let refused = |change: fn(&mut Inputs)| {
        run(|i| {
            whole(i);
            change(i);
        })
        .unwrap_err()
    };
    // Every day keeps its own limit, and a week ends at the whole equity.
    assert_eq!(
        refused(|i| i.state.realized_pnl_today = d("-250")),
        Reject::DailyBudget
    );
    assert_eq!(
        refused(|i| i.state.realized_pnl_week = d("-9950")),
        Reject::WeeklyBudget
    );
    assert_eq!(
        refused(|i| i.state.realized_pnl_week = d("-10000")),
        Reject::WeeklyLimit
    );
    // A limit that cannot be calculated counts as reached.
    assert_eq!(
        refused(|i| i.state.equity = Decimal::MAX),
        Reject::WeeklyLimit
    );
}

#[test]
fn cooldown_ends_after_its_duration() {
    run(|i| {
        i.state.consecutive_losses = 3;
        i.state.last_loss_at_ms = Some(NOW - 4 * 3_600_000);
    })
    .unwrap();
    run(|i| i.state.consecutive_losses = 2).unwrap();
}

#[test]
fn daily_budget_counts_open_risk() {
    // 3 % of 10 000 = 300: 200 open + 100 new fits exactly.
    run(|i| i.state.open_trades = vec![trade("ETHUSDT", "chan-b", "200")]).unwrap();
    let err = run(|i| i.state.open_trades = vec![trade("ETHUSDT", "chan-b", "200.01")]);
    assert_eq!(err.unwrap_err(), Reject::DailyBudget);
    // Realised loss and open risk add up; profits do not extend the budget.
    let err = run(|i| {
        i.state.realized_pnl_today = d("-100");
        i.state.open_trades = vec![trade("ETHUSDT", "chan-b", "100.01")];
    });
    assert_eq!(err.unwrap_err(), Reject::DailyBudget);
    let err = run(|i| {
        i.state.realized_pnl_today = d("500");
        i.state.open_trades = vec![trade("ETHUSDT", "chan-b", "250")];
    });
    assert_eq!(err.unwrap_err(), Reject::DailyBudget);
}

#[test]
fn leverage_keeps_liquidation_behind_the_stop() {
    // Ask 100, IOC cap 100.3, stop 96.3 filled 100 bps worse at 95.337:
    // 4.948 % from the cap. With 2.5 % maintenance margin:
    // floor(100 / (4.948 × 1.25 + 2.5)) = 11, not the mandate's 20.
    let mut m = mandate();
    m.max_leverage = 20;
    let s = signal(SignalSide::Buy, EntryPrice::Market, "96.3", &["104"]);
    let plan_with = |maintenance: Option<&str>| {
        let mut mk = market("99.9", "100");
        mk.maintenance_margin_pct = maintenance.map(d);
        evaluate_entry(&m, &state(), &s, &mk, NOW).unwrap()
    };
    let plan = plan_with(Some("2.5"));
    assert_eq!(plan.leverage, 11);
    assert_eq!(legs(&plan), vec![ioc("100.3")]);
    // Liquidation after a move of 100 / L − maintenance stays at least 1.25x
    // the distance to the slipped stop fill away.
    let fill_pct = (d("100.3") - d("95.337")) / d("100.3") * Decimal::ONE_HUNDRED;
    let liquidation_pct = Decimal::ONE_HUNDRED / Decimal::from(plan.leverage) - d("2.5");
    assert!(liquidation_pct >= fill_pct * d("1.25"));
    // Unknown, or lower than the mandate's 2.5 %: the mandate rate applies.
    assert_eq!(plan_with(None).leverage, 11);
    assert_eq!(plan_with(Some("1")).leverage, 11);
    // A higher bracket rate lowers the leverage further.
    assert_eq!(plan_with(Some("5")).leverage, 8);
    // The risk budget does not depend on the leverage.
    assert_eq!(plan_with(Some("5")).risk, plan.risk);
    // Tight stops are capped by the mandate.
    assert_eq!(run(|_| {}).unwrap().leverage, 5);
}

#[test]
fn leverage_accounts_for_the_stop_fill_slippage() {
    // Ask 50 000, cap 50 150, stop 49 000: the bare stop allows 18x, but the
    // budgeted fill at 48 510 (100 bps worse) is 3.27 % away:
    // floor(100 / (3.27 × 1.25 + 2.5)) = 15.
    let mut m = mandate();
    m.max_leverage = 20;
    let s = signal(SignalSide::Buy, EntryPrice::Market, "49000", &["52000"]);
    let leverage = |stop_bps: u32| {
        let mut m = m.clone();
        m.stop_slippage_bps = stop_bps;
        evaluate_entry(&m, &state(), &s, &market("49999.9", "50000"), NOW)
            .unwrap()
            .leverage
    };
    assert_eq!(leverage(100), 15);
    assert_eq!(leverage(1), 18);
    // Short mirror: bid 50 000, cap 49 850, stop 51 000 filled at 51 510.
    let s = signal(SignalSide::Sell, EntryPrice::Market, "51000", &["48000"]);
    let plan = evaluate_entry(&m, &state(), &s, &market("50000", "50000.1"), NOW).unwrap();
    assert_eq!(plan.leverage, 15);
}

#[test]
fn any_copied_trade_on_the_instrument_blocks_a_new_entry() {
    // The isolated leverage a plan sets applies to both sides of the symbol,
    // so even an opposite-side trade from another channel blocks.
    let opposite = |position_id: Option<u64>| {
        let mut short = trade("BTCUSDT", "chan-b", "0");
        short.side = PositionSide::Short;
        short.position_id = position_id;
        short
    };
    for trade in [opposite(Some(9)), opposite(None)] {
        let err = run(|i| i.state.open_trades = vec![trade.clone()]);
        assert_eq!(err.unwrap_err(), Reject::InstrumentAlreadyOpen);
    }
    // Another instrument does not.
    run(|i| i.state.open_trades = vec![trade("ETHUSDT", "chan-b", "0")]).unwrap();
    run(|i| i.signal.posted_at_ms = NOW + MAX_CLOCK_SKEW_MS).unwrap();
}

#[test]
fn take_profits_are_compared_as_rounded_triggers() {
    // TP 50150.05 is sent as 50150.0, equal to the IOC cap.
    let err = run(|i| {
        i.signal.intent.entry = EntryPrice::Market;
        i.signal.intent.tps = vec![d("50150.05")];
    });
    assert_eq!(err.unwrap_err(), Reject::EntryBeyondTp);
}

// ---- entry modes ----

#[test]
fn long_range_entry_modes() {
    let m = market("49999.9", "50000");
    let s = long_range();
    let split = evaluate_entry(&with_mode(EntryMode::Split), &state(), &s, &m, NOW).unwrap();
    assert_eq!(
        legs(&split),
        vec![gtc("49800", "low"), gtc("50100", "high")]
    );
    assert_eq!(split.risk, d("100"));
    assert_eq!(split.position_side, PositionSide::Long);
    assert!(split
        .legs
        .iter()
        .all(|leg| leg.sl_trigger_price == Some(d("49000"))
            && leg.side == jarvis_weex::Side::Buy
            && !leg.reduce_only));

    let best = evaluate_entry(&with_mode(EntryMode::BestPrice), &state(), &s, &m, NOW).unwrap();
    assert_eq!(legs(&best), vec![gtc("49800", "low")]);
    assert_eq!(best.risk, d("100"));

    let inside =
        evaluate_entry(&with_mode(EntryMode::MarketIfInside), &state(), &s, &m, NOW).unwrap();
    // IOC cap: 50000 × 1.003.
    assert_eq!(legs(&inside), vec![ioc("50150")]);
}

#[test]
fn short_range_entry_modes() {
    let m = market("50000", "50000.1");
    let s = short_range();
    let split = evaluate_entry(&with_mode(EntryMode::Split), &state(), &s, &m, NOW).unwrap();
    assert_eq!(
        legs(&split),
        vec![gtc("49900", "low"), gtc("50200", "high")]
    );
    assert_eq!(split.position_side, PositionSide::Short);
    assert!(split
        .legs
        .iter()
        .all(|leg| leg.side == jarvis_weex::Side::Sell));

    let best = evaluate_entry(&with_mode(EntryMode::BestPrice), &state(), &s, &m, NOW).unwrap();
    assert_eq!(legs(&best), vec![gtc("50200", "high")]);

    let inside =
        evaluate_entry(&with_mode(EntryMode::MarketIfInside), &state(), &s, &m, NOW).unwrap();
    // IOC cap: 50000 × 0.997.
    assert_eq!(legs(&inside), vec![ioc("49850")]);
}

#[test]
fn market_if_inside_outside_the_zone() {
    let mode = with_mode(EntryMode::MarketIfInside);
    let plan = |s: &Signal, bid: &str, ask: &str| {
        evaluate_entry(&mode, &state(), s, &market(bid, ask), NOW)
    };
    // Long, price above the zone: limit at the upper level.
    assert_eq!(
        legs(&plan(&long_range(), "50149.9", "50150").unwrap()),
        vec![gtc("50100", "high")]
    );
    // Long, price already below the zone: limit at the better (lower) level.
    assert_eq!(
        legs(&plan(&long_range(), "49749.9", "49750").unwrap()),
        vec![gtc("49800", "low")]
    );
    // Short, price below the zone: limit at the lower level.
    assert_eq!(
        legs(&plan(&short_range(), "49850", "49850.1").unwrap()),
        vec![gtc("49900", "low")]
    );
    // Short, price already above the zone: limit at the better (upper) level.
    assert_eq!(
        legs(&plan(&short_range(), "50250", "50250.1").unwrap()),
        vec![gtc("50200", "high")]
    );
}

#[test]
fn market_if_inside_past_the_zone_needs_a_valid_stop_distance() {
    let mode = with_mode(EntryMode::MarketIfInside);
    // Long below the zone with the stop 0.1 % under the live price.
    let mut s = long_range();
    s.intent.sl = d("49700");
    let err = evaluate_entry(&mode, &state(), &s, &market("49749.9", "49750"), NOW);
    assert_eq!(err.unwrap_err(), Reject::SlDistance);
    // Short above the zone with the stop 0.1 % over the live price.
    let mut s = short_range();
    s.intent.sl = d("50300");
    let err = evaluate_entry(&mode, &state(), &s, &market("50250", "50250.1"), NOW);
    assert_eq!(err.unwrap_err(), Reject::SlDistance);
}

#[test]
fn zone_edges_count_as_inside() {
    let mode = with_mode(EntryMode::MarketIfInside);
    for (bid, ask, cap) in [
        ("49799.9", "49800", "49949.4"),
        ("50099.9", "50100", "50250.3"),
    ] {
        let plan = evaluate_entry(&mode, &state(), &long_range(), &market(bid, ask), NOW).unwrap();
        assert_eq!(legs(&plan), vec![ioc(cap)], "{ask}");
    }
    for (bid, ask, cap) in [
        ("49900", "49900.1", "49750.3"),
        ("50200", "50200.1", "50049.4"),
    ] {
        let plan = evaluate_entry(&mode, &state(), &short_range(), &market(bid, ask), NOW).unwrap();
        assert_eq!(legs(&plan), vec![ioc(cap)], "{bid}");
    }
}

#[test]
fn single_limit_and_market_entries() {
    let m = market("49999.9", "50000");
    let s = signal(
        SignalSide::Buy,
        EntryPrice::Limit(d("49900")),
        "49000",
        &["51000"],
    );
    let plan = evaluate_entry(&mandate(), &state(), &s, &m, NOW).unwrap();
    assert_eq!(legs(&plan), vec![gtc("49900", "limit")]);
    let s = signal(SignalSide::Sell, EntryPrice::Market, "51000", &["49000"]);
    let plan = evaluate_entry(&mandate(), &state(), &s, &m, NOW).unwrap();
    // Sell IOC against the bid: 49999.9 × 0.997 = 49849.9003, rounded up.
    assert_eq!(legs(&plan), vec![ioc("49850")]);
}

#[test]
fn limit_prices_are_rounded_to_the_grid_toward_the_better_side() {
    let m = market("49999.9", "50000");
    let s = signal(
        SignalSide::Buy,
        EntryPrice::Limit(d("49900.08")),
        "49000",
        &["51000"],
    );
    let plan = evaluate_entry(&mandate(), &state(), &s, &m, NOW).unwrap();
    assert_eq!(legs(&plan), vec![gtc("49900", "limit")]);
}

// ---- market and limit ----

fn long_market_and_limit(tps: &[&str]) -> Signal {
    signal(
        SignalSide::Buy,
        EntryPrice::MarketAndLimit(d("49700")),
        "49000",
        tps,
    )
}

#[test]
fn market_and_limit_split_places_both_legs() {
    let m = market("49999.9", "50000");
    let plan = evaluate_entry(
        &mandate(),
        &state(),
        &long_market_and_limit(&["51000"]),
        &m,
        NOW,
    )
    .unwrap();
    assert_eq!(legs(&plan), vec![ioc("50150"), gtc("49700", "limit")]);
    assert_eq!(plan.risk, d("100"));
    assert_eq!(plan.dropped_market_leg, None);
}

#[test]
fn market_and_limit_drops_a_market_leg_beyond_tp1() {
    let m = market("49999.9", "50000");
    // The IOC cap 50150 is beyond TP1 50100.
    let plan = evaluate_entry(
        &mandate(),
        &state(),
        &long_market_and_limit(&["50100", "51000"]),
        &m,
        NOW,
    )
    .unwrap();
    assert_eq!(legs(&plan), vec![gtc("49700", "limit")]);
    assert_eq!(plan.dropped_market_leg, Some(Reject::EntryBeyondTp));
    assert_eq!(plan.risk, d("50"), "the limit keeps its half of the budget");

    // Short mirror: bid 50000, cap 49850 is below TP1 49900.
    let s = signal(
        SignalSide::Sell,
        EntryPrice::MarketAndLimit(d("50300")),
        "51000",
        &["49900"],
    );
    let plan = evaluate_entry(&mandate(), &state(), &s, &market("50000", "50000.1"), NOW).unwrap();
    assert_eq!(legs(&plan), vec![gtc("50300", "limit")]);
    assert_eq!(plan.dropped_market_leg, Some(Reject::EntryBeyondTp));
}

#[test]
fn market_and_limit_drops_a_market_leg_with_the_stop_out_of_band() {
    // 44 800 is 10.4 % under the live price but 9.86 % under the limit.
    let mut s = long_market_and_limit(&["51000"]);
    s.intent.sl = d("44800");
    let plan = evaluate_entry(&mandate(), &state(), &s, &market("49999.9", "50000"), NOW).unwrap();
    assert_eq!(legs(&plan), vec![gtc("49700", "limit")]);
    assert_eq!(plan.dropped_market_leg, Some(Reject::SlDistance));
}

#[test]
fn market_and_limit_single_leg_modes() {
    let m = market("49999.9", "50000");
    let best = evaluate_entry(
        &with_mode(EntryMode::BestPrice),
        &state(),
        &long_market_and_limit(&["51000"]),
        &m,
        NOW,
    )
    .unwrap();
    assert_eq!(legs(&best), vec![gtc("49700", "limit")]);

    let inside = with_mode(EntryMode::MarketIfInside);
    let plan = evaluate_entry(
        &inside,
        &state(),
        &long_market_and_limit(&["51000"]),
        &m,
        NOW,
    )
    .unwrap();
    assert_eq!(legs(&plan), vec![ioc("50150")]);
    assert_eq!(plan.risk, d("100"));

    // The only (market) leg is dropped: the limit takes the full budget.
    let plan = evaluate_entry(
        &inside,
        &state(),
        &long_market_and_limit(&["50100"]),
        &m,
        NOW,
    )
    .unwrap();
    assert_eq!(legs(&plan), vec![gtc("49700", "limit")]);
    assert_eq!(plan.dropped_market_leg, Some(Reject::EntryBeyondTp));
    assert_eq!(plan.risk, d("100"));
}

#[test]
fn market_and_limit_market_leg_needs_the_minimum_stop_distance_from_the_live_price() {
    // The stop is 0.1 % under the ask but 0.4 % under the IOC cap; the limit
    // at 50 100 is marketable, so it would fill near the ask as well.
    let s = signal(
        SignalSide::Buy,
        EntryPrice::MarketAndLimit(d("50100")),
        "49950",
        &["51000"],
    );
    let err = evaluate_entry(
        &with_mode(EntryMode::MarketIfInside),
        &state(),
        &s,
        &market("49999.9", "50000"),
        NOW,
    );
    assert_eq!(err.unwrap_err(), Reject::SlDistance);
}

#[test]
fn market_and_limit_still_rejects_a_stop_the_price_passed() {
    let s = long_market_and_limit(&["51000"]);
    let err = evaluate_entry(&mandate(), &state(), &s, &market("48900", "48900.1"), NOW);
    assert_eq!(err.unwrap_err(), Reject::SlWrongSide);
}

// ---- mis-scaled signals ----

#[test]
fn distance_from_market_catches_scaled_signals() {
    let m = market("49999.9", "50000");
    let check = |s: Signal| evaluate_entry(&mandate(), &state(), &s, &m, NOW).unwrap_err();
    // Every level divided by 1000 (`49.800` read with a decimal point).
    let scaled = signal(SignalSide::Buy, range("49.8", "50.1"), "49", &["51", "52"]);
    assert_eq!(check(scaled), Reject::SlDistance);
    // Every level multiplied by 1000.
    let scaled = signal(
        SignalSide::Buy,
        range("49800000", "50100000"),
        "49000000",
        &["51000000"],
    );
    assert_eq!(check(scaled), Reject::SlWrongSide);
    // A market signal with a correct stop but a scaled take-profit.
    let scaled = signal(SignalSide::Sell, EntryPrice::Market, "51000", &["49"]);
    assert_eq!(check(scaled), Reject::TpDistance);
    // A market-and-limit signal whose limit and stop are scaled.
    let scaled = signal(
        SignalSide::Buy,
        EntryPrice::MarketAndLimit(d("49.7")),
        "49",
        &["51000"],
    );
    assert_eq!(check(scaled), Reject::EntryDeviation);
}

// ---- loss bound ----

/// Tiny deterministic generator for the property test (xorshift64).
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// `base × (1 + sign × bps / 10 000)` on the price grid.
    fn offset(&mut self, base: Decimal, bps: u64, up: bool, precision: u32) -> Decimal {
        let fraction = Decimal::from(bps) / Decimal::from(10_000);
        let factor = if up {
            Decimal::ONE + fraction
        } else {
            Decimal::ONE - fraction
        };
        (base * factor).round_dp(precision)
    }
}

#[test]
fn worst_case_loss_of_all_legs_never_exceeds_the_risk_per_trade() {
    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    let mut accepted = 0;
    let mut dropped = 0;
    for _ in 0..4000 {
        let precision = 1 + rng.below(4) as u32;
        let mut r = rules();
        r.price_precision = precision;
        r.quantity_precision = rng.below(5) as u32;
        r.min_order_size = Decimal::new(1, r.quantity_precision);
        r.taker_fee = Decimal::new(rng.below(10) as i64, 4);
        let ask = Decimal::new(10_000 + rng.below(10_000_000) as i64, precision);
        let tick = Decimal::new(1, precision);
        let bid = ask - tick * Decimal::from(rng.below(3));
        let buy = rng.below(2) == 0;
        let reference = if buy { ask } else { bid };

        let mut m = mandate();
        m.risk_per_trade_pct = Decimal::new(1 + rng.below(20) as i64, 1);
        m.daily_loss_pct = Decimal::from(20);
        m.weekly_loss_pct = Decimal::from(50);
        m.slippage_bps = rng.below(101) as u32;
        m.stop_slippage_bps = 1 + rng.below(1000) as u32;
        m.max_leverage = 1 + rng.below(10) as u32;
        m.strategy.entry_mode = match rng.below(3) {
            0 => EntryMode::Split,
            1 => EntryMode::BestPrice,
            _ => EntryMode::MarketIfInside,
        };

        // Levels around the live price; the stop 0.3-9 % away on the loss
        // side, take-profits 0.1-5 % away on the profit side.
        let near = |rng: &mut XorShift| {
            let up = rng.below(2) == 0;
            let bps = rng.below(40);
            rng.offset(reference, bps, up, precision)
        };
        let sl_bps = 30 + rng.below(870);
        let sl = rng.offset(reference, sl_bps, !buy, precision);
        let (a, b) = (near(&mut rng), near(&mut rng));
        let (low, high) = (a.min(b), a.max(b));
        let entry = match rng.below(4) {
            0 => EntryPrice::Market,
            1 => EntryPrice::Limit(a),
            2 if low < high => EntryPrice::Range { low, high },
            2 => EntryPrice::Limit(low),
            _ => EntryPrice::MarketAndLimit(a),
        };
        let tps: Vec<Decimal> = (0..1 + rng.below(3))
            .map(|_| {
                let bps = 10 + rng.below(490);
                rng.offset(reference, bps, buy, precision)
            })
            .collect();
        let mut s = signal(
            if buy {
                SignalSide::Buy
            } else {
                SignalSide::Sell
            },
            entry,
            "1",
            &[],
        );
        s.intent.sl = sl;
        s.intent.tps = tps;

        let mut st = state();
        st.equity = Decimal::from(100 + rng.below(100_000));
        st.available_balance = st.equity * Decimal::new(1 + rng.below(20) as i64, 1);
        let mk = Market {
            environment: jarvis_weex::Environment::Simulation,
            rules: Some(r.clone()),
            quote: Quote { bid, ask },
            taker_fee: Decimal::new(rng.below(10) as i64, 4),
            maintenance_margin_pct: match rng.below(3) {
                0 => None,
                _ => Some(Decimal::new(rng.below(100) as i64, 1)),
            },
        };

        let Ok(plan) = evaluate_entry(&m, &st, &s, &mk, NOW) else {
            continue;
        };
        accepted += 1;
        dropped += usize::from(plan.dropped_market_leg.is_some());
        let budget = st.equity * m.risk_per_trade_pct / Decimal::ONE_HUNDRED;
        assert!(plan.risk <= budget);
        let fee = mk.taker_fee.max(r.taker_fee);
        let stop_slip = Decimal::from(m.stop_slippage_bps) / Decimal::from(10_000);
        let stop = plan.stop_loss;
        let worst: Decimal = plan
            .legs
            .iter()
            .map(|leg| {
                let fill = leg.price.unwrap();
                let per_unit = if buy {
                    let exit = stop * (Decimal::ONE - stop_slip);
                    fill - exit + fee * (fill + exit)
                } else {
                    let exit = stop * (Decimal::ONE + stop_slip);
                    exit - fill + fee * (fill + exit)
                };
                assert!(per_unit > Decimal::ZERO);
                leg.quantity * per_unit
            })
            .sum();
        assert!(worst <= budget, "{worst} > {budget}: {s:?} {plan:?}");
        // Liquidation stays behind every leg's budgeted stop fill.
        let maintenance = mk
            .maintenance_margin_pct
            .unwrap_or(Decimal::ZERO)
            .max(m.maintenance_margin_pct);
        let room = Decimal::ONE_HUNDRED / Decimal::from(plan.leverage) - maintenance;
        for leg in &plan.legs {
            let fill = leg.price.unwrap();
            let exit = if buy {
                stop * (Decimal::ONE - stop_slip)
            } else {
                stop * (Decimal::ONE + stop_slip)
            };
            let distance = (fill - exit).abs() / fill * Decimal::ONE_HUNDRED;
            assert!(
                distance * d("1.25") <= room,
                "{distance} vs {room} at {}x: {plan:?}",
                plan.leverage
            );
        }
    }
    assert!(accepted > 1000, "only {accepted} plans accepted");
    assert!(dropped > 0, "no market leg was dropped");
}

// ---- take-profit allocation ----

fn allocation(pcts: &[&str]) -> Strategy {
    Strategy {
        tp_allocation_pct: pcts.iter().map(|p| d(p)).collect(),
        ..Strategy::default()
    }
}

fn tp_sizes(
    strategy: &Strategy,
    r: &SymbolRules,
    tps: &[&str],
    qty: &str,
) -> Vec<(String, Decimal)> {
    let tps: Vec<Decimal> = tps.iter().map(|tp| d(tp)).collect();
    take_profit_orders(strategy, r, PositionSide::Long, &tps, d(qty), KEY)
        .into_iter()
        .map(|order| {
            assert_eq!(order.plan_type, jarvis_weex::PlanType::TakeProfit);
            assert_eq!(order.execute_price, None);
            (
                order.client_algo_id.as_str().to_owned(),
                order.quantity.unwrap(),
            )
        })
        .collect()
}

fn tp_id(level: &str) -> String {
    client_order_id(KEY, level).as_str().to_owned()
}

#[test]
fn tp_allocation_splits_the_position() {
    let r = rules();
    assert_eq!(
        tp_sizes(&allocation(&["20", "80"]), &r, &["51000", "52000"], "0.1"),
        vec![(tp_id("tp1"), d("0.02")), (tp_id("tp2"), d("0.08"))]
    );
    // 20 % runner.
    assert_eq!(
        tp_sizes(&allocation(&["50", "30"]), &r, &["51000", "52000"], "0.1"),
        vec![(tp_id("tp1"), d("0.05")), (tp_id("tp2"), d("0.03"))]
    );
    // Levels the signal lacks go to its last take-profit.
    assert_eq!(
        tp_sizes(&allocation(&["20", "80"]), &r, &["51000"], "0.1"),
        vec![(tp_id("tp1"), d("0.1"))]
    );
    // A third take-profit without allocation gets no order.
    assert_eq!(
        tp_sizes(
            &allocation(&["20", "80"]),
            &r,
            &["51000", "52000", "53000"],
            "0.1"
        )
        .len(),
        2
    );
    // Without take-profits or allocation everything is the runner.
    assert!(tp_sizes(&allocation(&["20", "80"]), &r, &[], "0.1").is_empty());
    assert!(tp_sizes(&allocation(&[]), &r, &["51000"], "0.1").is_empty());
}

#[test]
fn tp_allocation_rounds_down_and_leaves_dust_to_the_runner() {
    let sizes = tp_sizes(
        &allocation(&["33", "33", "34"]),
        &rules(),
        &["51000", "52000", "53000"],
        "0.001",
    );
    assert_eq!(
        sizes.iter().map(|(_, q)| *q).collect::<Vec<_>>(),
        vec![d("0.0003"), d("0.0003"), d("0.0003")]
    );
}

#[test]
fn tp_levels_below_the_minimum_merge_forward() {
    let mut r = rules();
    r.min_order_size = d("0.01");
    // TP1's 0.005 is too small and joins TP2.
    assert_eq!(
        tp_sizes(
            &allocation(&["10", "10", "80"]),
            &r,
            &["51000", "52000", "53000"],
            "0.05"
        ),
        vec![(tp_id("tp2"), d("0.01")), (tp_id("tp3"), d("0.04"))]
    );
    // The last level's 0.005 is too small and stays with the runner.
    assert_eq!(
        tp_sizes(&allocation(&["80", "10"]), &r, &["51000", "52000"], "0.05"),
        vec![(tp_id("tp1"), d("0.04"))]
    );
    // Capped at the max order size; the excess stays with the runner.
    r.max_order_size = d("0.03");
    assert_eq!(
        tp_sizes(&allocation(&["80"]), &r, &["51000"], "0.05"),
        vec![(tp_id("tp1"), d("0.03"))]
    );
}

#[test]
fn tp_triggers_round_toward_the_entry() {
    let r = rules();
    let strategy = allocation(&["100"]);
    let long = take_profit_orders(
        &strategy,
        &r,
        PositionSide::Long,
        &[d("51000.37")],
        d("1"),
        KEY,
    );
    assert_eq!(long[0].trigger_price, d("51000.3"));
    let short = take_profit_orders(
        &strategy,
        &r,
        PositionSide::Short,
        &[d("48999.91")],
        d("1"),
        KEY,
    );
    assert_eq!(short[0].trigger_price, d("49000.0"));
    assert_eq!(short[0].position_side, PositionSide::Short);
}

#[test]
fn entry_plan_carries_take_profits_for_the_planned_size() {
    let plan = run(|i| i.mandate.strategy.tp_allocation_pct = vec![d("20"), d("80")]).unwrap();
    let total: Decimal = plan.legs.iter().map(|leg| leg.quantity).sum();
    let tp_total: Decimal = plan.take_profits.iter().filter_map(|tp| tp.quantity).sum();
    assert_eq!(plan.take_profits.len(), 2);
    assert!(tp_total <= total && total - tp_total < d("0.001"));
}

// ---- follow-ups ----

fn long_trade() -> Trade {
    trade("BTCUSDT", CHANNEL, "100")
}

fn short_trade() -> Trade {
    Trade {
        side: PositionSide::Short,
        sl: d("51000"),
        ..long_trade()
    }
}

fn quote(bid: &str, ask: &str) -> Quote {
    Quote {
        bid: d(bid),
        ask: d(ask),
    }
}

fn followup_at(trade: &Trade, actions: &[Action], q: Quote) -> FollowupPlan {
    evaluate_followup(&mandate().strategy, trade, actions, &rules(), q).unwrap()
}

/// Follow-ups with the bid at 50 400.
fn followup(trade: &Trade, actions: &[Action]) -> FollowupPlan {
    followup_at(trade, actions, quote("50400", "50400.1"))
}

fn btc() -> Symbol {
    Symbol::new("BTCUSDT").unwrap()
}

fn move_sl(price: &str) -> ManagementStep {
    ManagementStep::MoveSl {
        symbol: btc(),
        position_id: 77,
        stop_loss: d(price),
        sl_order_id: Some(501),
    }
}

/// Close by position id, then cancel the trade's stop and take-profit.
fn close() -> Vec<ManagementStep> {
    vec![
        ManagementStep::Close {
            symbol: btc(),
            position_id: 77,
        },
        ManagementStep::CancelConditional {
            symbol: btc(),
            order_id: 501,
        },
        ManagementStep::CancelConditional {
            symbol: btc(),
            order_id: 601,
        },
    ]
}

fn cancel() -> ManagementStep {
    ManagementStep::CancelEntry {
        symbol: btc(),
        client_order_id: ClientOrderId::new("jc-pending").unwrap(),
    }
}

fn cancel_and_close() -> Vec<ManagementStep> {
    let mut steps = vec![cancel()];
    steps.extend(close());
    steps
}

fn partial(qty: &str) -> ManagementStep {
    ManagementStep::ClosePartial {
        symbol: btc(),
        position_id: 77,
        position_side: PositionSide::Long,
        quantity: d(qty),
    }
}

fn steps(steps: Vec<ManagementStep>) -> FollowupPlan {
    FollowupPlan {
        steps,
        skipped: Vec::new(),
    }
}

fn skipped(followup: Action, reason: Reject) -> FollowupPlan {
    FollowupPlan {
        steps: Vec::new(),
        skipped: vec![(followup, reason)],
    }
}

#[test]
fn stop_moves_only_toward_less_risk() {
    let t = long_trade();
    assert_eq!(
        followup(&t, &[Action::MoveSlToEntry]),
        steps(vec![cancel(), move_sl("50000")])
    );
    assert_eq!(
        followup(&t, &[Action::UpdateSl(d("49500"))]),
        steps(vec![cancel(), move_sl("49500")])
    );
    let wider = Action::UpdateSl(d("48500"));
    assert_eq!(
        followup(&t, &[wider]),
        skipped(wider, Reject::RiskIncreasing)
    );
    assert_eq!(
        followup(&t, &[Action::UpdateSl(d("49000"))]),
        steps(Vec::new())
    );
    // Already past the entry: moving to the entry would add risk, so nothing.
    let trailing = Trade {
        sl: d("50200"),
        ..long_trade()
    };
    assert_eq!(
        followup(&trailing, &[Action::MoveSlToEntry]),
        steps(Vec::new())
    );
    // Without pending entries only the stop moves; a second move in the
    // batch cancels nothing again.
    let filled = Trade {
        pending_entries: Vec::new(),
        ..long_trade()
    };
    assert_eq!(
        followup(&filled, &[Action::MoveSlToEntry]),
        steps(vec![move_sl("50000")])
    );
    assert_eq!(
        followup(&t, &[Action::UpdateSl(d("49500")), Action::MoveSlToEntry]),
        steps(vec![cancel(), move_sl("49500"), move_sl("50000")])
    );

    let s = short_trade();
    let below = quote("49600", "49600.1");
    assert_eq!(
        followup_at(&s, &[Action::MoveSlToEntry], below),
        steps(vec![cancel(), move_sl("50000")])
    );
    let wider = Action::UpdateSl(d("51500"));
    assert_eq!(
        followup_at(&s, &[wider], below),
        skipped(wider, Reject::RiskIncreasing)
    );
    assert_eq!(
        followup_at(&s, &[Action::UpdateSl(d("50500"))], below),
        steps(vec![cancel(), move_sl("50500")])
    );
}

#[test]
fn every_stop_order_moves_and_is_cancelled() {
    // Split entries: one stop per filled leg.
    let two_stops = Trade {
        sl_order_ids: vec![501, 502],
        pending_entries: Vec::new(),
        tp_order_ids: Vec::new(),
        ..long_trade()
    };
    let moved = |id: Option<u64>| ManagementStep::MoveSl {
        symbol: btc(),
        position_id: 77,
        stop_loss: d("50000"),
        sl_order_id: id,
    };
    assert_eq!(
        followup(&two_stops, &[Action::MoveSlToEntry]),
        steps(vec![moved(Some(501)), moved(Some(502))])
    );
    let cancel_stop = |order_id| ManagementStep::CancelConditional {
        symbol: btc(),
        order_id,
    };
    assert_eq!(
        followup(&two_stops, &[Action::CloseAll]),
        steps(vec![close()[0].clone(), cancel_stop(501), cancel_stop(502)])
    );
    // No stop order id known: one full-position stop.
    let unknown = Trade {
        sl_order_ids: Vec::new(),
        pending_entries: Vec::new(),
        ..long_trade()
    };
    assert_eq!(
        followup(&unknown, &[Action::MoveSlToEntry]),
        steps(vec![moved(None)])
    );
}

#[test]
fn stop_beyond_the_live_price_is_skipped() {
    // Long with the bid at 50 400: a stop at 50 400 or above would fire.
    let through = Action::UpdateSl(d("50400"));
    assert_eq!(
        followup(&long_trade(), &[through]),
        skipped(through, Reject::StopBeyondMarket)
    );
    // TP1 with the price already back under the entry.
    assert_eq!(
        followup_at(&long_trade(), &[Action::Tp1Hit], quote("49900", "49900.1")),
        skipped(Action::Tp1Hit, Reject::StopBeyondMarket)
    );
}

#[test]
fn a_refused_stop_change_never_blocks_a_close() {
    let t = long_trade();
    for bad in [
        Action::UpdateSl(d("48000")),
        Action::UpdateSl(d("50400")),
        Action::UpdateSl(Decimal::ZERO),
        Action::ClosePartial(d("150")),
    ] {
        // Refused change first: the close still happens.
        let plan = followup(&t, &[bad, Action::CloseAll]);
        assert_eq!(plan.steps, cancel_and_close(), "{bad:?}");
        assert_eq!(plan.skipped.len(), 1, "{bad:?}");
        // Close first: the batch ends there.
        assert_eq!(
            followup(&t, &[Action::CloseAll, bad]),
            steps(cancel_and_close()),
            "{bad:?}"
        );
        // A partial close and a cancel go through as well.
        let plan = followup(&t, &[bad, Action::ClosePartial(d("50")), Action::Cancel]);
        assert_eq!(plan.steps, vec![partial("0.05"), cancel()], "{bad:?}");
    }
}

#[test]
fn a_batch_is_checked_against_the_stop_it_already_moved() {
    let lower = Action::UpdateSl(d("49800"));
    assert_eq!(
        followup(&long_trade(), &[Action::MoveSlToEntry, lower]),
        FollowupPlan {
            steps: vec![cancel(), move_sl("50000")],
            skipped: vec![(lower, Reject::RiskIncreasing)],
        }
    );
}

#[test]
fn partial_closes_round_down_and_skip_dust() {
    let t = long_trade();
    assert_eq!(
        followup(
            &t,
            &[Action::ClosePartial(d("33")), Action::ClosePartial(d("50"))]
        ),
        steps(vec![partial("0.033"), partial("0.0335")])
    );
    let tiny = Trade {
        quantity: d("0.0002"),
        ..long_trade()
    };
    let dust = Action::ClosePartial(d("10"));
    assert_eq!(
        followup(&tiny, &[dust]),
        skipped(dust, Reject::SizeBelowMin)
    );
    // 100 % is a full close, pending entries and conditional orders included.
    assert_eq!(
        followup(&t, &[Action::ClosePartial(d("100"))]),
        steps(cancel_and_close())
    );
    for bad in ["0", "-5", "100.1"] {
        let bad = Action::ClosePartial(d(bad));
        assert_eq!(followup(&t, &[bad]), skipped(bad, Reject::InvalidFollowup));
    }
}

#[test]
fn close_all_and_cancel() {
    let t = long_trade();
    assert_eq!(
        followup(&t, &[Action::CloseAll, Action::MoveSlToEntry]),
        steps(cancel_and_close())
    );
    // Cancel touches pending entries only and never closes the position.
    assert_eq!(
        followup(&t, &[Action::Cancel, Action::Cancel]),
        steps(vec![cancel()])
    );
    assert_eq!(
        followup(&t, &[Action::Cancel, Action::CloseAll]),
        steps(cancel_and_close())
    );
}

#[test]
fn pending_only_trades_have_nothing_to_move_or_close() {
    let pending = Trade {
        quantity: Decimal::ZERO,
        position_id: None,
        sl_order_ids: Vec::new(),
        tp_order_ids: Vec::new(),
        ..long_trade()
    };
    assert_eq!(
        followup(
            &pending,
            &[Action::MoveSlToEntry, Action::ClosePartial(d("50"))]
        ),
        steps(Vec::new())
    );
    let wider = Action::UpdateSl(d("48000"));
    assert_eq!(
        followup(&pending, &[wider]),
        skipped(wider, Reject::RiskIncreasing)
    );
    assert_eq!(
        followup(&pending, &[Action::CloseAll]),
        steps(vec![cancel()])
    );
}

#[test]
fn tp1_and_trim_some_follow_the_strategy() {
    let t = long_trade();
    assert_eq!(
        followup(&t, &[Action::Tp1Hit, Action::TrimSome]),
        steps(vec![cancel(), move_sl("50000")])
    );
    let mut m = mandate();
    m.strategy.tp1_moves_sl_to_entry = false;
    m.strategy.trim_some = TrimSome::Ignore;
    let plan = evaluate_followup(
        &m.strategy,
        &t,
        &[Action::Tp1Hit, Action::TrimSome],
        &rules(),
        quote("50400", "50400.1"),
    );
    assert_eq!(plan.unwrap(), steps(Vec::new()));
}

#[test]
fn unusable_followup_inputs_are_errors() {
    let other = Trade {
        symbol: Symbol::new("ETHUSDT").unwrap(),
        ..long_trade()
    };
    let close_all = [Action::CloseAll];
    let eval = |trade: &Trade, q: Quote| {
        evaluate_followup(&mandate().strategy, trade, &close_all, &rules(), q).unwrap_err()
    };
    assert_eq!(
        eval(&other, quote("50400", "50400.1")),
        Reject::SymbolRulesMissing
    );
    assert_eq!(
        eval(&long_trade(), quote("50400", "50399")),
        Reject::InvalidMarket
    );
    let broken = Trade {
        sl: Decimal::ZERO,
        ..long_trade()
    };
    assert_eq!(
        eval(&broken, quote("50400", "50400.1")),
        Reject::InvalidState
    );
}

#[test]
fn flatten_closes_each_position_by_id_and_clears_its_orders() {
    let mut eth = trade("ETHUSDT", "chan-b", "0");
    eth.position_id = Some(88);
    eth.pending_entries.clear();
    eth.sl_order_ids.clear();
    eth.tp_order_ids = vec![701, 702];
    let pending = Trade {
        position_id: None,
        quantity: Decimal::ZERO,
        sl_order_ids: Vec::new(),
        tp_order_ids: Vec::new(),
        ..long_trade()
    };
    let eth_symbol = Symbol::new("ETHUSDT").unwrap();
    let mut expected = cancel_and_close();
    expected.extend([
        ManagementStep::Close {
            symbol: eth_symbol.clone(),
            position_id: 88,
        },
        ManagementStep::CancelConditional {
            symbol: eth_symbol.clone(),
            order_id: 701,
        },
        ManagementStep::CancelConditional {
            symbol: eth_symbol,
            order_id: 702,
        },
        cancel(),
    ]);
    assert_eq!(flatten(&[long_trade(), eth, pending]), expected);
    assert!(flatten(&[]).is_empty());
}

/// The protocol crate has its own copy of the symbol rule.
#[test]
fn mandates_allow_exactly_the_symbols_weex_has() {
    let symbols = [
        "BTCUSDT",
        "1000PEPEUSDT",
        "",
        "btcusdt",
        "BTC-USDT",
        "BTC USDT",
        "ÄUSDT",
    ];
    let longest = "A".repeat(32);
    let too_long = "A".repeat(33);
    for symbol in symbols
        .into_iter()
        .chain([longest.as_str(), too_long.as_str()])
    {
        let mandate = Mandate::with_defaults(Environment::Simulation, 1, vec![symbol.into()]);
        assert_eq!(
            mandate.validate().is_ok(),
            Symbol::new(symbol).is_ok(),
            "{symbol}"
        );
    }
}
