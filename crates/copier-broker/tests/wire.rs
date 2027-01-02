//! The exact bytes on the broker socket. Core and the broker are built from
//! the same types, but may run in different versions during an update. A
//! change here is a change of the protocol.

use jarvis_copier_broker::{
    AutoDisable, BrokerError, BrokerRequest, FollowupReply, HaltReply, Issue, Link, MandateReply,
    OpenReply, ReleaseRefusal, ReleaseReply, Reply, SkipReason, StatusReply, SymbolsReply,
    TradeIssue, TradePhase, TradeReply,
};
use jarvis_copier_risk::{EntryMode, Environment, Reject, TrimSome};
use jarvis_signal_template::{Action, EntryPrice};
use serde::{de::DeserializeOwned, Serialize};

const MANDATE: &str = r#"{"environment":"simulation","expires_at_ms":1800000000000,"instruments":["BTCUSDT"],"risk_per_trade_pct":"0.5","daily_loss_pct":"3","weekly_loss_pct":"8","max_open_positions":3,"max_trades_per_day":10,"max_leverage":5,"sl_min_distance_pct":"0.2","sl_max_distance_pct":"10","tp_max_distance_pct":"50","max_signal_age_ms":60000,"max_entry_deviation_bps":50,"slippage_bps":30,"stop_slippage_bps":100,"maintenance_margin_pct":"2.5","cooldown_after_losses":3,"cooldown_ms":14400000,"strategy":{"entry_mode":"split","tp1_moves_sl_to_entry":true,"tp_allocation_pct":["50","50"],"trim_some":"move_sl_to_entry"}}"#;
const OPEN_TRADE: &str = r#"{"strategy_id":"alpha","message_id":"1200","symbol":"BTCUSDT","side":"LONG","phase":"open","reconciling":false,"entries_resting":true,"protected":true,"filled":"0.02","remaining":"0.01","entry":"50000.5","stop_loss":"49000","moving_stop_to":"50000.5","take_profits":["51000","52000"],"leverage":5,"weex_maintenance_margin_pct":"0.15","opened_at_ms":1800000000000,"closed_at_ms":null,"realized_pnl":null,"issue":null}"#;
const CLOSED_TRADE: &str = r#"{"strategy_id":"alpha","message_id":"1100-e5","symbol":"BTCUSDT","side":"SHORT","phase":"closed","reconciling":false,"entries_resting":false,"protected":false,"filled":"0.02","remaining":"0","entry":"50000","stop_loss":"51000","moving_stop_to":null,"take_profits":[],"leverage":null,"weex_maintenance_margin_pct":null,"opened_at_ms":1,"closed_at_ms":2,"realized_pnl":"-1.5","issue":"pnl_estimated"}"#;

/// Reads `json` and writes the same bytes again.
#[track_caller]
fn same<T: Serialize + DeserializeOwned>(json: &str) -> T {
    let value: T = serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_eq!(serde_json::to_string(&value).unwrap(), json);
    value
}

/// Every variant of an enum with its code. A new variant does not compile
/// until it is listed.
macro_rules! codes {
    ($type:ident, $json:expr, { $($variant:ident = $code:literal,)* }) => {{
        #[allow(dead_code)]
        fn all_listed(value: $type) {
            match value { $($type::$variant => {})* }
        }
        $(
            let json = $json($code);
            assert_eq!(serde_json::to_string(&$type::$variant).unwrap(), json);
            assert_eq!(serde_json::from_str::<$type>(&json).unwrap(), $type::$variant);
        )*
    }};
}

fn text(code: &str) -> String {
    format!("\"{code}\"")
}

#[test]
fn requests() {
    let signed = |operation: &str| {
        format!(
            r#"{{"request_id":"01010101-0101-0101-0101-010101010101","nonce_hex":"02","user_id":"03030303-0303-0303-0303-030303030303","device_id":"04040404-0404-0404-0404-040404040404","issued_at":"2027-01-15T08:00:00Z","expires_at":"2027-01-15T08:05:00Z","operation":{operation},"signature_hex":"05"}}"#
        )
    };
    let resume = signed(r#"{"environment":"production","expected_state_sha256":"06"}"#);
    let grant = signed(&format!(
        r#"{{"strategy_id":"alpha","mandate":{MANDATE},"expected_state_sha256":"06"}}"#
    ));
    let open = |intent: &str| {
        format!(
            r#"{{"kind":"open","request":{{"strategy_id":"alpha","environment":"simulation","message_id":"1200","posted_at_ms":1,"edited_at_ms":2,"intent":{intent}}}}}"#
        )
    };
    let samples = [
        ("status", r#"{"kind":"status"}"#.to_string()),
        (
            "halt",
            r#"{"kind":"halt","flatten":true,"environment":null}"#.into(),
        ),
        (
            "halt",
            r#"{"kind":"halt","flatten":false,"environment":"production"}"#.into(),
        ),
        ("resume", format!(r#"{{"kind":"resume","signed":{resume}}}"#)),
        (
            "set_mandate",
            format!(r#"{{"kind":"set_mandate","signed":{grant}}}"#),
        ),
        (
            "tighten",
            format!(r#"{{"kind":"tighten","strategy_id":"alpha","mandate":{MANDATE}}}"#),
        ),
        (
            "disable",
            r#"{"kind":"disable","strategy_id":"alpha","environment":"simulation"}"#.into(),
        ),
        (
            "open",
            open(
                r#"{"instrument":"BTCUSDT","side":"buy","entry":{"range":{"low":"49000","high":"50000"}},"sl":"48000","tps":["51000","52000.5"]}"#,
            ),
        ),
        (
            "open",
            open(r#"{"instrument":"BTCUSDT","side":"sell","entry":"market","sl":"51000","tps":[]}"#),
        ),
        (
            "open",
            open(
                r#"{"instrument":"BTCUSDT","side":"buy","entry":{"limit":"50000"},"sl":"48000","tps":["51000"]}"#,
            ),
        ),
        (
            "open",
            open(
                r#"{"instrument":"BTCUSDT","side":"buy","entry":{"market_and_limit":"49500"},"sl":"48000","tps":["51000"]}"#,
            ),
        ),
        (
            "followup",
            r#"{"kind":"followup","request":{"strategy_id":"alpha","environment":"simulation","message_id":"1201-e5","posted_at_ms":1,"target_message_id":"1200","link":"reply","actions":["move_sl_to_entry","close_all",{"close_partial":"50"},{"update_sl":"49500"},"cancel","tp1_hit","trim_some"]}}"#.into(),
        ),
        (
            "mandate",
            r#"{"kind":"mandate","strategy_id":"alpha","environment":"simulation"}"#.into(),
        ),
        (
            "trade",
            r#"{"kind":"trade","strategy_id":"alpha","environment":"simulation","message_id":"1200","followup_id":"1201-d"}"#.into(),
        ),
        (
            "symbols",
            r#"{"kind":"symbols","environment":"simulation"}"#.into(),
        ),
        (
            "release",
            r#"{"kind":"release","request":{"environment":"simulation","strategy_id":"alpha","message_id":"1200","symbol":"BTCUSDT","side":"LONG","stated":false,"confirm":"0a1b2c3d"}}"#.into(),
        ),
    ];
    for (kind, json) in &samples {
        let request: BrokerRequest = same(json);
        assert_eq!(request.kind(), *kind);
        // No object in a request may have a field the broker does not know.
        for (at, _) in json.match_indices('{') {
            let mut extra = json.clone();
            extra.insert_str(at + 1, r#""extra":1,"#);
            let error = serde_json::from_str::<BrokerRequest>(&extra).expect_err(&extra);
            let error = error.to_string();
            // The second is for an entry or action, which has one key.
            assert!(
                error.starts_with("unknown ") || error.contains("map with a single key"),
                "{error}: {extra}"
            );
        }
        // A new request, entry or action must be added to `samples`.
        match request {
            BrokerRequest::Status {}
            | BrokerRequest::Halt { .. }
            | BrokerRequest::Resume { .. }
            | BrokerRequest::SetMandate { .. }
            | BrokerRequest::Tighten { .. }
            | BrokerRequest::Disable { .. }
            | BrokerRequest::Mandate { .. }
            | BrokerRequest::Trade { .. }
            | BrokerRequest::Release { .. }
            | BrokerRequest::Symbols { .. } => {}
            BrokerRequest::Open { request } => match request.intent.entry {
                EntryPrice::Market
                | EntryPrice::Limit(_)
                | EntryPrice::Range { .. }
                | EntryPrice::MarketAndLimit(_) => {}
            },
            BrokerRequest::Followup { request } => {
                for action in request.actions {
                    match action {
                        Action::MoveSlToEntry
                        | Action::CloseAll
                        | Action::ClosePartial(_)
                        | Action::UpdateSl(_)
                        | Action::Cancel
                        | Action::Tp1Hit
                        | Action::TrimSome => {}
                    }
                }
            }
        }
    }
    // What a caller may leave out.
    for json in [
        r#"{"kind":"halt","flatten":true}"#.to_string(),
        r#"{"kind":"trade","strategy_id":"alpha","environment":"simulation","message_id":"1"}"#
            .into(),
        open(r#"{"instrument":"BTCUSDT","side":"sell","entry":"market","sl":"5","tps":[]}"#)
            .replace(r#","edited_at_ms":2"#, ""),
        format!(r#"{{"kind":"tighten","strategy_id":"alpha","mandate":{MANDATE}}}"#)
            .replace(r#","stop_slippage_bps":100"#, ""),
    ] {
        serde_json::from_str::<BrokerRequest>(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    }
}

#[test]
fn replies() {
    let trade = [OPEN_TRADE, CLOSED_TRADE];
    let environment = |account: &str| {
        format!(
            r#"{{"available":true,"credentials":true,"halted":false,"flatten_pending":false,"halt_persisted":true,"reset":false,"halt_sha256":"06","reconciled":true,"account":{account},"strategies":[{{"id":"alpha","enabled":false,"environment":"simulation","expires_at_ms":1,"mandate_sha256":"07","disabled_reason":"weekly_limit"}},{{"id":"beta","enabled":true,"environment":"simulation","expires_at_ms":1,"mandate_sha256":"07","disabled_reason":null}}],"trades":[{}]}}"#,
            trade.join(",")
        )
    };
    let simulation = environment(
        r#"{"balance":{"equity":"10000","available":"9000.5","read_at_ms":1},"pnl_24h":"-1.5","pnl_7d":"2","daily_used":"1.5","weekly_used":"0"}"#,
    );
    let production = environment(
        r#"{"balance":null,"pnl_24h":"0","pnl_7d":"0","daily_used":"0","weekly_used":"0"}"#,
    );
    same::<Reply<StatusReply>>(&format!(
        r#"{{"ok":{{"version":"0.1.0","live_enabled":false,"issues":["state_reset"],"simulation":{simulation},"production":{production}}}}}"#
    ));
    same::<Reply<HaltReply>>(
        r#"{"ok":{"simulation":{"halted":true,"flatten_pending":true,"persisted":true},"production":{"halted":false,"flatten_pending":false,"persisted":false}}}"#,
    );
    same::<HaltReply>(
        r#"{"simulation":{"halted":true,"flatten_pending":true,"persisted":true,"ledger_too_new":true},"production":{"halted":true,"flatten_pending":false,"persisted":true}}"#,
    );
    for json in [
        format!(r#"{{"result":"accepted","trade":{OPEN_TRADE}}}"#),
        format!(r#"{{"result":"duplicate","trade":{CLOSED_TRADE}}}"#),
        r#"{"result":"rejected","reason":"signal_too_old"}"#.into(),
    ] {
        match same::<OpenReply>(&json) {
            OpenReply::Accepted { .. }
            | OpenReply::Duplicate { .. }
            | OpenReply::Rejected { .. } => {}
        }
    }
    for json in [
        format!(
            r#"{{"result":"applied","trade":{OPEN_TRADE},"skipped":[{{"action":{{"close_partial":"50"}},"reason":"no_position"}},{{"action":"cancel","reason":"risk_increasing"}}]}}"#
        ),
        r#"{"result":"duplicate"}"#.into(),
        r#"{"result":"no_open_trade"}"#.into(),
        r#"{"result":"not_unique"}"#.into(),
    ] {
        match same::<FollowupReply>(&json) {
            FollowupReply::Applied { .. }
            | FollowupReply::Duplicate
            | FollowupReply::NoOpenTrade
            | FollowupReply::NotUnique => {}
        }
    }
    same::<MandateReply>(&format!(r#"{{"mandate":{MANDATE},"mandate_sha256":"06"}}"#));
    same::<MandateReply>(r#"{"mandate":null,"mandate_sha256":"06"}"#);
    let ended = CLOSED_TRADE.replace(
        r#""issue":"pnl_estimated""#,
        r#""issue":"order_unresolved","ended_by_owner":"owner_stated""#,
    );
    same::<ReleaseReply>(&format!(
        r#"{{"trade":{ended},"symbol":"BTCUSDT","orders":[{{"order_id":null,"client_order_id":"jc1","reduces":false,"quantity":"1","filled":"0","state":"sent","unresolved_since_ms":5}}],"seen":{{"positions":[["SHORT","1"]],"orders":[7],"conditional_orders":1}},"proof":"seen_on_weex","assumed_loss":"10","refusals":["position_open"],"code":"0a1b2c3d","released":false}}"#
    ));
    same::<TradeReply>(&format!(
        r#"{{"trade":{OPEN_TRADE},"running":false,"ledger_since_ms":1,"followup_handled":true}}"#
    ));
    let read = OPEN_TRADE.replace(
        r#""issue":null"#,
        r#""issue":null,"stop_confirmed_at_ms":3,"read_at_ms":4"#,
    );
    assert_ne!(read, OPEN_TRADE);
    same::<TradeReply>(&format!(
        r#"{{"trade":{read},"running":false,"ledger_since_ms":1,"followup_handled":true}}"#
    ));
    same::<TradeReply>(
        r#"{"trade":null,"running":true,"ledger_since_ms":1,"followup_handled":false}"#,
    );
    same::<SymbolsReply>(
        r#"{"symbols":[{"symbol":"BTCUSDT","price_precision":1,"quantity_precision":4,"min_order_size":"0.0001","max_order_size":"100","max_position_size":null,"max_leverage":100,"taker_fee":"0.0006"}]}"#,
    );
}

#[test]
fn error_codes() {
    same::<Reply<()>>(r#"{"error":{"code":"busy"}}"#);
    codes!(BrokerError, |code: &str| format!(r#"{{"code":"{code}"}}"#), {
        InvalidRequest = "invalid_request",
        Busy = "busy",
        Timeout = "timeout",
        PeerNotAllowed = "peer_not_allowed",
        InvalidApproval = "invalid_approval",
        ApprovalExpired = "approval_expired",
        DeviceNotTrusted = "device_not_trusted",
        InvalidSignature = "invalid_signature",
        ApprovalReplayed = "approval_replayed",
        StateChanged = "state_changed",
        EnvironmentNotEnabled = "environment_not_enabled",
        InvalidMandate = "invalid_mandate",
        NotTighter = "not_tighter",
        UnknownStrategy = "unknown_strategy",
        UnknownTrade = "unknown_trade",
        TooManyStrategies = "too_many_strategies",
        StateUnavailable = "state_unavailable",
        FlattenPending = "flatten_pending",
        CredentialsMissing = "credentials_missing",
        LedgerTooNew = "ledger_too_new",
        CredentialsRefused = "credentials_refused",
        TrustedKeysMissing = "trusted_keys_missing",
        StrategyDisabled = "strategy_disabled",
        NotReconciled = "not_reconciled",
        ExchangeUnavailable = "exchange_unavailable",
        ClockSkew = "clock_skew",
        SymbolInUse = "symbol_in_use",
        PositionMode = "position_mode",
    });
}

#[test]
fn other_codes() {
    codes!(Reject, text, {
        InvalidMandate = "invalid_mandate",
        Halted = "halted",
        Expired = "expired",
        EnvironmentMismatch = "environment_mismatch",
        WeeklyLimit = "weekly_limit",
        InvalidState = "invalid_state",
        InstrumentNotAllowed = "instrument_not_allowed",
        SymbolRulesMissing = "symbol_rules_missing",
        InvalidMarket = "invalid_market",
        SlMissing = "sl_missing",
        SlWrongSide = "sl_wrong_side",
        SlDistance = "sl_distance",
        TpDistance = "tp_distance",
        SignalTooOld = "signal_too_old",
        SignalFromFuture = "signal_from_future",
        TooManyTakeProfits = "too_many_take_profits",
        InvalidLevels = "invalid_levels",
        EntryDeviation = "entry_deviation",
        EntryBeyondTp = "entry_beyond_tp",
        Leverage = "leverage",
        SizeBelowMin = "size_below_min",
        LiquidationBeforeSl = "liquidation_before_sl",
        OpenPositionsLimit = "open_positions_limit",
        InstrumentAlreadyOpen = "instrument_already_open",
        DailyBudget = "daily_budget",
        TradesPerDay = "trades_per_day",
        Cooldown = "cooldown",
        WeeklyBudget = "weekly_budget",
        RiskIncreasing = "risk_increasing",
        StopBeyondMarket = "stop_beyond_market",
        InvalidFollowup = "invalid_followup",
    });
    for (reason, code) in [
        (SkipReason::NotAllowedForLink, "not_allowed_for_link"),
        (SkipReason::NoPosition, "no_position"),
        (SkipReason::EntryCancelled, "entry_cancelled"),
        (SkipReason::ForeignQuantity, "foreign_quantity"),
        (SkipReason::TooManyFollowups, "too_many_followups"),
        (SkipReason::ClosingAll, "closing_all"),
        (SkipReason::Risk(Reject::Halted), "halted"),
    ] {
        assert_eq!(same::<SkipReason>(&text(code)), reason);
        match reason {
            SkipReason::NotAllowedForLink
            | SkipReason::NoPosition
            | SkipReason::EntryCancelled
            | SkipReason::ForeignQuantity
            | SkipReason::TooManyFollowups
            | SkipReason::ClosingAll
            | SkipReason::Risk(_) => {}
        }
    }
    codes!(Issue, text, {
        CredentialsMissing = "credentials_missing",
        CredentialsRefused = "credentials_refused",
        TrustedKeysMissing = "trusted_keys_missing",
        StateReset = "state_reset",
        HaltNotPersisted = "halt_not_persisted",
        ProductionMandatesWhileLiveDisabled = "production_mandates_while_live_disabled",
        LedgerReset = "ledger_reset",
        LedgerTooNew = "ledger_too_new",
        LedgerNewerFields = "ledger_newer_fields",
        LedgerNotPersisted = "ledger_not_persisted",
        StrategyAutoDisabled = "strategy_auto_disabled",
        SignerNotTrusted = "signer_not_trusted",
        TradeNeedsAttention = "trade_needs_attention",
    });
    codes!(AutoDisable, text, {
        WeeklyLimit = "weekly_limit",
        StopFailed = "stop_failed",
        OrderUnresolved = "order_unresolved",
        CloseFailed = "close_failed",
        SignerNotTrusted = "signer_not_trusted",
    });
    codes!(TradeIssue, text, {
        EntryRejected = "entry_rejected",
        OrderUnresolved = "order_unresolved",
        TakeProfitMissing = "take_profit_missing",
        ForeignQuantity = "foreign_quantity",
        StopMissing = "stop_missing",
        StopMoveFailed = "stop_move_failed",
        PartialCloseFailed = "partial_close_failed",
        CloseFailed = "close_failed",
        PnlEstimated = "pnl_estimated",
        AppearedAfterRelease = "appeared_after_release",
    });
    codes!(ReleaseRefusal, text, {
        SimulationOnly = "simulation_only",
        NotHalted = "not_halted",
        RequestRunning = "request_running",
        OtherSymbol = "other_symbol",
        AlreadyClosed = "already_closed",
        Unreadable = "unreadable",
        PositionOpen = "position_open",
        OrderOpen = "order_open",
        NotStuck = "not_stuck",
        KeyConfigured = "key_configured",
        NotStated = "not_stated",
        CodeNotValid = "code_not_valid",
        TooSoon = "too_soon",
    });
    codes!(TradePhase, text, {
        Open = "open",
        Closing = "closing",
        Closed = "closed",
    });
    codes!(Link, text, {
        Reply = "reply",
        LastSignal = "last_signal",
        Edit = "edit",
        Delete = "delete",
    });
    codes!(Environment, text, {
        Simulation = "simulation",
        Production = "production",
    });
    codes!(EntryMode, text, {
        Split = "split",
        BestPrice = "best_price",
        MarketIfInside = "market_if_inside",
    });
    codes!(TrimSome, text, {
        MoveSlToEntry = "move_sl_to_entry",
        Ignore = "ignore",
    });
}
