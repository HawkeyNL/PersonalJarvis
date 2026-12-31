use super::*;
use serde_json::json;

const AUTHOR: &str = "111222333";

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn msg(text: &str) -> Message {
    Message {
        id: "m1".into(),
        author_id: AUTHOR.into(),
        text: text.into(),
        reply_to: None,
        has_attachments: false,
    }
}

fn reply(text: &str) -> Message {
    Message {
        reply_to: Some("m0".into()),
        ..msg(text)
    }
}

/// Style A: "XAUUSD BUY 2350-2345 SL 2338 TP1 2360 TP2 2370", range written
/// high first, with optional follow-ups.
fn style_a() -> serde_json::Value {
    json!({
        "version": 1,
        "authors": [AUTHOR],
        "instruments": { "XAUUSD": ["xauusd", "gold"], "BTCUSD": ["btcusd", "btc"] },
        "entry_pattern": r"\b(?P<instrument>[a-z]+) (?P<side>buy|sell) (?P<entry_high>[0-9.,]+) ?- ?(?P<entry_low>[0-9.,]+) sl (?P<sl>[0-9.,]+)(?: tp1 (?P<tp1>[0-9.,]+))?(?: tp2 (?P<tp2>[0-9.,]+))?",
        "side_words": { "buy": ["buy"], "sell": ["sell"] },
        "followups": [
            { "action": "move_sl_to_entry", "pattern": r"(?:move )?sl to (?:entry|be)(?: now)?|breakeven" },
            { "action": "close_partial", "pattern": r"close (?P<percent>[0-9]+) ?%(?: here)?" },
            { "action": "close_all", "pattern": r"close all" },
            { "action": "update_sl", "pattern": r"new sl (?P<sl>[0-9.,]+)" },
            { "action": "cancel", "pattern": r"cancel(?:led)?" }
        ],
        "decimal_separator": "."
    })
}

/// Style B: "🟢 LONG #BTC entry 64000 sl 62500 tp 66000", single entry.
fn style_b() -> serde_json::Value {
    json!({
        "version": 1,
        "authors": [AUTHOR],
        "instruments": { "BTCUSD": ["btc"], "ETHUSD": ["eth"] },
        "entry_pattern": r"(?P<side>long|short) #(?P<instrument>[a-z]+) entry (?P<entry>[0-9.,]+) sl (?P<sl>[0-9.,]+)(?: tp (?P<tp1>[0-9.,]+))?",
        "side_words": { "buy": ["long"], "sell": ["short"] },
        "decimal_separator": "."
    })
}

/// Style B without an entry price: every signal is a market order.
fn market() -> serde_json::Value {
    let mut v = style_b();
    v["entry_pattern"] = json!(
        r"(?P<side>long|short) #(?P<instrument>[a-z]+) sl (?P<sl>[0-9.,]+)(?: tp (?P<tp1>[0-9.,]+))?"
    );
    v
}

/// Style C: comma decimals, "Verkoop GOUD @ 2350,5 stop 2360,0 doel 2340,25".
fn style_c() -> serde_json::Value {
    json!({
        "version": 1,
        "authors": [AUTHOR],
        "instruments": { "XAUUSD": ["goud"] },
        "entry_pattern": r"(?P<side>koop|verkoop) (?P<instrument>\w+) @ (?P<entry>[0-9.,]+) stop (?P<sl>[0-9.,]+) doel (?P<tp1>[0-9.,]+)",
        "side_words": { "buy": ["koop"], "sell": ["verkoop"] },
        "decimal_separator": ","
    })
}

fn compile(value: &serde_json::Value) -> CompiledTemplate {
    Template::compile(&value.to_string()).unwrap()
}

fn compile_err(value: &serde_json::Value) -> TemplateError {
    Template::compile(&value.to_string()).unwrap_err()
}

fn skipped(template: &CompiledTemplate, message: &Message) -> SkipReason {
    match template.parse(message) {
        Outcome::Skipped(reason) => reason,
        other => panic!("expected a skip, got {other:?}"),
    }
}

fn intent(template: &CompiledTemplate, text: &str) -> Intent {
    match template.parse(&msg(text)) {
        Outcome::Entry(intent) => intent,
        other => panic!("expected an entry, got {other:?}"),
    }
}

#[test]
fn style_a_range_entry() {
    let t = compile(&style_a());
    let i = intent(&t, "XAUUSD BUY 2350-2345 SL 2338 TP1 2360 TP2 2370");
    assert_eq!(
        i,
        Intent {
            instrument: "XAUUSD".into(),
            side: Side::Buy,
            entry: EntryPrice::Range {
                low: dec("2345"),
                high: dec("2350")
            },
            sl: dec("2338"),
            tps: vec![dec("2360"), dec("2370")],
        }
    );
    let i = intent(&t, "**Gold** sell 2350.5 - 2345 sl 2360 tp1 2330");
    assert_eq!(i.instrument, "XAUUSD");
    assert_eq!(i.side, Side::Sell);
    assert_eq!(i.tps, vec![dec("2330")]);
}

#[test]
fn style_b_limit_and_market() {
    let t = compile(&style_b());
    let i = intent(&t, "🟢 LONG #BTC entry 64000 sl 62500 tp 66000");
    assert_eq!(i.instrument, "BTCUSD");
    assert_eq!(i.entry, EntryPrice::Limit(dec("64000")));
    assert_eq!(i.sl, dec("62500"));
    assert_eq!(i.tps, vec![dec("66000")]);

    let t = compile(&market());
    let i = intent(&t, "🔴 short #eth sl 3500 tp 3200");
    assert_eq!(i.side, Side::Sell);
    assert_eq!(i.entry, EntryPrice::Market);
}

#[test]
fn missing_entry_price_is_not_a_market_order() {
    let mut v = style_b();
    v["entry_pattern"] = json!(
        r"(?P<side>long|short) #(?P<instrument>[a-z]+)(?: entry (?P<entry>[0-9.,]+))? sl (?P<sl>[0-9.,]+)(?: tp (?P<tp1>[0-9.,]+))?"
    );
    let t = compile(&v);
    let m = msg("🔴 short #eth sl 3500 tp 3200");
    assert_eq!(skipped(&t, &m), SkipReason::NoMatch);
}

#[test]
fn style_c_comma_decimals() {
    let t = compile(&style_c());
    let i = intent(&t, "Verkoop GOUD @ 2350,5 stop 2360,0 doel 2340,25");
    assert_eq!(i.side, Side::Sell);
    assert_eq!(i.entry, EntryPrice::Limit(dec("2350.5")));
    assert_eq!(i.sl, dec("2360"));
    assert_eq!(i.tps, vec![dec("2340.25")]);
    // A dot is not the decimal separator here, and thousands separators are
    // never accepted.
    for text in [
        "Verkoop GOUD @ 2350.5 stop 2360 doel 2340",
        "Verkoop GOUD @ 2.350,5 stop 2360 doel 2340",
        "Verkoop GOUD @ 2350,5,1 stop 2360 doel 2340",
        "Verkoop GOUD @ 2350, stop 2360 doel 2340",
    ] {
        assert_eq!(skipped(&t, &msg(text)), SkipReason::InvalidNumber, "{text}");
    }
}

#[test]
fn ambiguous_thousands_separator_is_rejected() {
    let t = compile(&style_a());
    let m = msg("XAUUSD BUY 2,350.5-2345 SL 2338 TP1 2360");
    assert_eq!(skipped(&t, &m), SkipReason::InvalidNumber);
}

#[test]
fn number_parser_is_strict() {
    assert_eq!(parse_number("2350", '.'), Some(dec("2350")));
    assert_eq!(parse_number("0.00012345", '.'), Some(dec("0.00012345")));
    for bad in [
        "", ".5", "5.", "1.2.3", "1_000", "+5", "-5", "1e5", "١٢٣", " 5",
    ] {
        assert_eq!(parse_number(bad, '.'), None, "{bad:?}");
    }
    assert!(parse_number(&"9".repeat(MAX_DIGITS), '.').is_some());
    assert_eq!(parse_number(&"9".repeat(MAX_DIGITS + 1), '.'), None);
    assert_eq!(parse_number("1.12345678901", '.'), None);
}

#[test]
fn huge_and_long_numbers_are_invalid() {
    let t = compile(&style_b());
    let huge = format!("long #btc entry {} sl 1 tp 2", "9".repeat(40));
    assert_eq!(skipped(&t, &msg(&huge)), SkipReason::InvalidNumber);
    let precise = "long #btc entry 64000.12345678901 sl 1 tp 70000";
    assert_eq!(skipped(&t, &msg(precise)), SkipReason::InvalidNumber);
}

#[test]
fn homoglyph_instrument_is_not_accepted() {
    let t = compile(&style_a());
    // "ХАUUSD" with Cyrillic Ха: NFKC keeps them, so the alias never matches.
    let m = msg("\u{0425}\u{0410}UUSD BUY 2350-2345 SL 2338 TP1 2360");
    // `[a-z]` does not match them and there is no word boundary inside.
    assert_eq!(skipped(&t, &m), SkipReason::NoMatch);

    let t = compile(&style_c());
    // `\w` also matches Cyrillic, so this one reaches the alias lookup.
    let m = msg("koop G\u{041E}UD @ 2350 stop 2340 doel 2360");
    assert_eq!(skipped(&t, &m), SkipReason::UnknownInstrument);
}

#[test]
fn full_width_forms_fold_to_ascii() {
    let t = compile(&style_a());
    let i = intent(
        &t,
        "ＸＡＵＵＳＤ ＢＵＹ ２３５０-２３４５ SL ２３３８ TP1 ２３６０",
    );
    assert_eq!(i.instrument, "XAUUSD");
    assert_eq!(i.sl, dec("2338"));
}

#[test]
fn zero_width_split_words_are_joined() {
    let t = compile(&style_a());
    let i = intent(
        &t,
        "XAU\u{200B}USD B\u{200D}UY 2350-2345 S\u{FEFF}L 2338 TP1 23\u{2060}60",
    );
    assert_eq!(i.instrument, "XAUUSD");
    assert_eq!(i.tps, vec![dec("2360")]);
}

#[test]
fn bidi_controls_are_stripped_and_logical_order_is_parsed() {
    let t = compile(&style_a());
    let i = intent(
        &t,
        "\u{202E}XAUUSD\u{202C} \u{2067}SELL\u{2069} 2350-2345 SL 2360 TP1 2330",
    );
    assert_eq!(i.side, Side::Sell);
    // Text that only looks like a signal when rendered right to left does not
    // parse: matching sees the logical order.
    let m = msg("\u{202E}0632 1PT 8332 LS 5432-0532 YUB DSUUAX");
    assert_eq!(skipped(&t, &m), SkipReason::NoMatch);
}

#[test]
fn double_signal_is_ambiguous() {
    let t = compile(&style_a());
    let m =
        msg("XAUUSD BUY 2350-2345 SL 2338 TP1 2360 and BTCUSD SELL 64000-63000 SL 65000 TP1 60000");
    assert_eq!(skipped(&t, &m), SkipReason::Ambiguous);
}

#[test]
fn entry_and_followup_in_one_message_is_ambiguous() {
    let mut v = style_a();
    v["followups"] = json!([{ "action": "close_all", "pattern": ".*close all.*" }]);
    let t = compile(&v);
    let m = reply("close all, XAUUSD BUY 2350-2345 SL 2338 TP1 2360");
    assert_eq!(skipped(&t, &m), SkipReason::Ambiguous);
}

#[test]
fn wrong_side_levels_are_inconsistent() {
    let t = compile(&style_a());
    for text in [
        // buy with SL above the range
        "XAUUSD BUY 2350-2345 SL 2355 TP1 2360",
        // buy with a TP inside the range
        "XAUUSD BUY 2350-2345 SL 2338 TP1 2348",
        // sell with TP above entry
        "XAUUSD SELL 2350-2345 SL 2360 TP1 2370",
        // range written the wrong way round
        "XAUUSD BUY 2345-2350 SL 2338 TP1 2360",
        // zero levels
        "XAUUSD BUY 2350-2345 SL 0 TP1 2360",
    ] {
        assert_eq!(
            skipped(&t, &msg(text)),
            SkipReason::InconsistentLevels,
            "{text}"
        );
    }
    let t = compile(&market());
    assert_eq!(
        skipped(&t, &msg("long #btc sl 66000 tp 64000")),
        SkipReason::InconsistentLevels
    );
    let t = compile(&style_b());
    assert_eq!(
        skipped(&t, &msg("short #btc entry 64000 sl 63000 tp 60000")),
        SkipReason::InconsistentLevels
    );
}

#[test]
fn other_skip_reasons() {
    let t = compile(&style_a());
    let stranger = Message {
        author_id: "999".into(),
        ..msg("XAUUSD BUY 2350-2345 SL 2338 TP1 2360")
    };
    assert_eq!(skipped(&t, &stranger), SkipReason::AuthorNotAllowed);

    let image = Message {
        has_attachments: true,
        ..msg("new setup, see chart")
    };
    assert_eq!(skipped(&t, &image), SkipReason::ImageOnly);
    assert_eq!(skipped(&t, &msg("good morning")), SkipReason::NoMatch);

    let long = msg(&format!(
        "XAUUSD BUY 2350-2345 SL 2338 TP1 2360 {}",
        "x".repeat(MAX_MESSAGE_BYTES)
    ));
    assert_eq!(skipped(&t, &long), SkipReason::TooLong);
    // NFKC can expand text: U+FDFA becomes 18 characters.
    let expanding = msg(&"\u{FDFA}".repeat(MAX_MESSAGE_BYTES / 3));
    assert_eq!(skipped(&t, &expanding), SkipReason::TooLong);

    assert_eq!(
        skipped(&t, &msg("EURUSD BUY 1.10-1.09 SL 1.08 TP1 1.12")),
        SkipReason::UnknownInstrument
    );
}

#[test]
fn followups() {
    let t = compile(&style_a());
    let followup = |m: &Message| match t.parse(m) {
        Outcome::Followup {
            action,
            reply_to,
            value,
        } => {
            assert_eq!(reply_to, "m0");
            (action, value)
        }
        other => panic!("expected a follow-up, got {other:?}"),
    };
    assert_eq!(
        followup(&reply("Move SL to BE now")),
        (FollowupAction::MoveSlToEntry, None)
    );
    assert_eq!(
        followup(&reply("close 50% here")),
        (FollowupAction::ClosePartial, Some(dec("50")))
    );
    assert_eq!(
        followup(&reply("new SL 2352.5")),
        (FollowupAction::UpdateSl, Some(dec("2352.5")))
    );
    assert_eq!(
        followup(&reply("close all")),
        (FollowupAction::CloseAll, None)
    );
    assert_eq!(
        followup(&reply("cancelled")),
        (FollowupAction::Cancel, None)
    );

    assert_eq!(
        skipped(&t, &msg("close all")),
        SkipReason::FollowupWithoutReply
    );
    assert_eq!(skipped(&t, &reply("close 150%")), SkipReason::InvalidNumber);
    assert_eq!(skipped(&t, &reply("close 0%")), SkipReason::InvalidNumber);
}

#[test]
fn two_matching_followups_are_ambiguous() {
    let mut v = style_a();
    v["followups"] = json!([
        { "action": "close_all", "pattern": "close all" },
        { "action": "cancel", "pattern": "close (?:all|everything)" }
    ]);
    let t = compile(&v);
    assert_eq!(skipped(&t, &reply("close all")), SkipReason::Ambiguous);
}

#[test]
fn replay_counts_outcomes() {
    let t = compile(&style_a());
    let messages = [
        msg("XAUUSD BUY 2350-2345 SL 2338 TP1 2360"),
        reply("close 50%"),
        msg("hello"),
        msg("hi"),
        Message {
            author_id: "1".into(),
            ..msg("x")
        },
    ];
    let report = t.replay(&messages);
    assert_eq!(report.entries, 1);
    assert_eq!(report.followups, 1);
    assert_eq!(report.skipped[&SkipReason::NoMatch], 2);
    assert_eq!(report.skipped[&SkipReason::AuthorNotAllowed], 1);
    assert_eq!(report.outcomes.len(), 5);

    let value = serde_json::to_value(&report).unwrap();
    assert_eq!(value["skipped"]["no_match"], 2);
    assert_eq!(value["outcomes"][0]["outcome"]["entry"]["side"], "buy");
    assert_eq!(value["outcomes"][0]["outcome"]["entry"]["sl"], "2338");
    assert_eq!(
        value["outcomes"][1]["outcome"]["followup"]["action"],
        "close_partial"
    );
    assert_eq!(value["outcomes"][2]["outcome"]["skipped"], "no_match");
}

#[test]
fn template_validation_failures() {
    let mut v = style_a();
    v["entry_pattern"] = json!(r"(?P<side>buy) (?P<instrument>\w+) (?P<entry>\d+)");
    assert!(matches!(compile_err(&v), TemplateError::MissingGroup("sl")));

    let mut v = style_a();
    v["entry_pattern"] = json!(r"(?P<side>buy) (?P<instrument>\w+) sl (?P<sl>\d+) (?P<lots>\d+)");
    assert!(matches!(compile_err(&v), TemplateError::UnknownGroup(g) if g == "lots"));

    let mut v = style_a();
    v["instruments"]["BTCUSD"] = json!(["btc", "GOLD"]);
    assert!(matches!(compile_err(&v), TemplateError::DuplicateAlias(a) if a == "gold"));

    let mut v = style_a();
    v["entry_pattern"] = json!(format!("{}(?P<sl>x)", "a".repeat(MAX_PATTERN_BYTES)));
    assert!(matches!(compile_err(&v), TemplateError::PatternTooLong));

    // Short source, huge program: caught by the size limit.
    let mut v = style_a();
    v["entry_pattern"] = json!(r"(?P<side>\w{100})(?P<instrument>\w{100})(?P<sl>\w{100})");
    assert!(matches!(compile_err(&v), TemplateError::Regex(_)));

    let mut v = style_a();
    v["entry_pattern"] = json!(
        r"(?P<side>buy) (?P<instrument>\w+) (?P<entry>\d+)-(?P<entry_low>\d+) sl (?P<sl>\d+)"
    );
    assert!(matches!(compile_err(&v), TemplateError::EntryGroups));

    let mut v = style_a();
    v["followups"] = json!([{ "action": "update_sl", "pattern": "new sl" }]);
    assert!(matches!(compile_err(&v), TemplateError::MissingGroup("sl")));

    let mut v = style_a();
    v["followups"] = json!([{ "action": "close_all", "pattern": r"close (?P<percent>\d+)" }]);
    assert!(matches!(compile_err(&v), TemplateError::UnknownGroup(_)));

    let mut v = style_a();
    v["instruments"]["XAUUSD"] = json!([]);
    assert!(matches!(compile_err(&v), TemplateError::Invalid("aliases")));

    let mut v = style_a();
    v["instruments"]["xau-usd"] = json!(["xau"]);
    assert!(matches!(
        compile_err(&v),
        TemplateError::Invalid("instrument")
    ));

    let mut v = style_a();
    v["authors"] = json!(["12ab"]);
    assert!(matches!(
        compile_err(&v),
        TemplateError::Invalid("author id")
    ));

    let mut v = style_a();
    v["authors"] = json!((0..=MAX_AUTHORS).map(|n| n.to_string()).collect::<Vec<_>>());
    assert!(matches!(compile_err(&v), TemplateError::TooMany("authors")));

    let mut v = style_a();
    v["side_words"]["sell"] = json!(["sell", "BUY"]);
    assert!(matches!(compile_err(&v), TemplateError::Invalid(_)));

    let mut v = style_a();
    v["version"] = json!(2);
    assert!(matches!(compile_err(&v), TemplateError::UnsupportedVersion));

    let mut v = style_a();
    v["leverage"] = json!(10);
    assert!(matches!(compile_err(&v), TemplateError::Json(_)));

    let mut v = style_a();
    v["followups"] = json!([{ "action": "open_hedge", "pattern": "hedge" }]);
    assert!(matches!(compile_err(&v), TemplateError::Json(_)));

    let mut v = style_a();
    v["decimal_separator"] = json!("'");
    assert!(matches!(compile_err(&v), TemplateError::Json(_)));

    assert!(matches!(
        Template::compile(&" ".repeat(MAX_TEMPLATE_BYTES + 1)),
        Err(TemplateError::TooLarge)
    ));
}

// Regression tests from review.

#[test]
fn markdown_between_digits_does_not_join_numbers() {
    let t = compile(&style_a());
    for text in [
        "XAUUSD BUY 2000-1995 SL 1990 TP1 2010|2020",
        "XAUUSD BUY 2000-1995 SL 1990 TP1 2010~2020",
    ] {
        assert_eq!(intent(&t, text).tps, vec![dec("2010")], "{text}");
    }
}

#[test]
fn tag_characters_and_fillers_are_stripped() {
    let t = compile(&style_a());
    let i = intent(
        &t,
        "XAUUSD BU\u{3164}Y 2000-1995 SL 19\u{E0030}90 TP1 20\u{FFF9}10",
    );
    assert_eq!(i.side, Side::Buy);
    assert_eq!(i.sl, dec("1990"));
    assert_eq!(i.tps, vec![dec("2010")]);
}

#[test]
fn capture_that_is_part_of_a_longer_number_is_invalid() {
    let mut v = style_b();
    v["entry_pattern"] = json!(
        r"(?P<side>long|short) #(?P<instrument>[a-z]+) entry (?P<entry>[0-9]+(?:\.[0-9]+)?) sl (?P<sl>[0-9]+(?:\.[0-9]+)?)(?: tp (?P<tp1>[0-9]+(?:\.[0-9]+)?))?"
    );
    let t = compile(&v);
    for text in [
        "long #btc entry 2000 sl 1,990 tp 2100",
        "long #btc entry 62000 sl 61000 tp 63,000",
        "long #btc entry 2000 sl 19\u{0301}90 tp 2100",
    ] {
        assert_eq!(skipped(&t, &msg(text)), SkipReason::InvalidNumber, "{text}");
    }
    // A trailing full stop or comma is punctuation, not more number.
    assert_eq!(
        intent(&t, "long #btc entry 2000 sl 1990, tp 2100.").sl,
        dec("1990")
    );
}

#[test]
fn patterns_matching_empty_string_are_rejected() {
    let mut v = style_a();
    v["followups"] = json!([{ "action": "close_all", "pattern": "tp hit|" }]);
    assert!(matches!(compile_err(&v), TemplateError::MatchesEmpty));

    let mut v = style_a();
    v["entry_pattern"] = json!(r"(?:(?P<side>buy) (?P<instrument>[a-z]+) sl (?P<sl>[0-9]+))?");
    assert!(matches!(compile_err(&v), TemplateError::MatchesEmpty));
}

#[test]
fn followups_must_match_the_whole_message() {
    let mut v = style_a();
    v["followups"] = json!([{ "action": "close_all", "pattern": "close" }]);
    let t = compile(&v);
    let m = reply("I would not close here yet");
    assert_eq!(skipped(&t, &m), SkipReason::NoMatch);
    assert!(matches!(t.parse(&reply("Close")), Outcome::Followup { .. }));

    // A pattern that closes the wrapper's group cannot escape the anchors.
    v["followups"] = json!([{ "action": "close_all", "pattern": "a)|(?:close" }]);
    assert!(matches!(compile_err(&v), TemplateError::Regex(_)));
}

#[test]
fn non_ascii_aliases_and_side_words_are_rejected() {
    let mut v = style_a();
    v["instruments"]["XAGUSD"] = json!(["g\u{043E}ld"]);
    assert!(matches!(compile_err(&v), TemplateError::Invalid("aliases")));

    let mut v = style_a();
    v["side_words"]["buy"] = json!(["b\u{0443}y"]);
    assert!(matches!(
        compile_err(&v),
        TemplateError::Invalid("side words")
    ));
}

#[test]
fn duplicate_instrument_keys_are_rejected() {
    let json = style_a().to_string().replacen(
        r#""instruments":{"#,
        r#""instruments":{"XAUUSD":["spot"],"#,
        1,
    );
    assert!(json.contains(r#""XAUUSD":["spot"]"#));
    assert!(matches!(
        Template::compile(&json),
        Err(TemplateError::Json(_))
    ));
}

#[test]
fn close_partial_requires_percent_group() {
    let mut v = style_a();
    v["followups"] = json!([{ "action": "close_partial", "pattern": "close half" }]);
    assert!(matches!(
        compile_err(&v),
        TemplateError::MissingGroup("percent")
    ));
}

#[test]
fn lookalike_letters_and_apostrophe_separators_are_rejected() {
    let t = compile(&style_a());
    for text in [
        "XAUUSD BUY 2350-2345 SL 23O8 TP1 2360",
        "XAUUSD BUY 2350-2345 SL 233l TP1 2360",
        "XAUUSD BUY 2350-2345 SL 2338\u{2160} TP1 2360",
        "XAUUSD BUY 2350-2345 SL 2'338 TP1 2360",
        "XAUUSD BUY 2350-2345 SL 2\u{2019}338 TP1 2360",
    ] {
        assert_eq!(skipped(&t, &msg(text)), SkipReason::InvalidNumber, "{text}");
    }
}
