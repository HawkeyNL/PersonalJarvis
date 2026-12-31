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
        "entry_patterns": [r"\b(?P<instrument>[a-z]+) (?P<side>buy|sell) (?P<entry_high>[0-9.,]+) ?- ?(?P<entry_low>[0-9.,]+) sl (?P<sl>[0-9.,]+)(?: tp1 (?P<tp1>[0-9.,]+))?(?: tp2 (?P<tp2>[0-9.,]+))?"],
        "side_words": { "buy": ["buy"], "sell": ["sell"] },
        "followups": [
            { "actions": ["move_sl_to_entry"], "pattern": r"(?:move )?sl to (?:entry|be)(?: now)?|breakeven" },
            { "actions": ["close_partial"], "pattern": r"close (?P<percent>[0-9]+) ?%(?: here)?" },
            { "actions": ["close_all"], "pattern": r"close all" },
            { "actions": ["update_sl"], "pattern": r"new sl (?P<sl>[0-9.,]+)" },
            { "actions": ["cancel"], "pattern": r"cancel(?:led)?" }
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
        "entry_patterns": [r"(?P<side>long|short) #(?P<instrument>[a-z]+) entry (?P<entry>[0-9.,]+) sl (?P<sl>[0-9.,]+)(?: tp (?P<tp1>[0-9.,]+))?"],
        "side_words": { "buy": ["long"], "sell": ["short"] },
        "decimal_separator": "."
    })
}

/// Style B without an entry price: every signal is a market order.
fn market() -> serde_json::Value {
    let mut v = style_b();
    v["entry_patterns"] = json!([
        r"(?P<side>long|short) #(?P<instrument>[a-z]+) sl (?P<sl>[0-9.,]+)(?: tp (?P<tp1>[0-9.,]+))?"
    ]);
    v
}

/// Style C: comma decimals, "Verkoop GOUD @ 2350,5 stop 2360,0 doel 2340,25".
fn style_c() -> serde_json::Value {
    json!({
        "version": 1,
        "authors": [AUTHOR],
        "instruments": { "XAUUSD": ["goud"] },
        "entry_patterns": [r"(?P<side>koop|verkoop) (?P<instrument>\w+) @ (?P<entry>[0-9.,]+) stop (?P<sl>[0-9.,]+) doel (?P<tp1>[0-9.,]+)"],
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
    v["entry_patterns"] = json!([
        r"(?P<side>long|short) #(?P<instrument>[a-z]+)(?: entry (?P<entry>[0-9.,]+))? sl (?P<sl>[0-9.,]+)(?: tp (?P<tp1>[0-9.,]+))?"
    ]);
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
    assert_eq!(parse_number("2350", '.', None), Some(dec("2350")));
    assert_eq!(
        parse_number("0.00012345", '.', None),
        Some(dec("0.00012345"))
    );
    for bad in [
        "", ".5", "5.", "1.2.3", "1_000", "+5", "-5", "1e5", "١٢٣", " 5",
    ] {
        assert_eq!(parse_number(bad, '.', None), None, "{bad:?}");
    }
    assert!(parse_number(&"9".repeat(MAX_DIGITS), '.', None).is_some());
    assert_eq!(parse_number(&"9".repeat(MAX_DIGITS + 1), '.', None), None);
    assert_eq!(parse_number("1.12345678901", '.', None), None);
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
    v["followups"] = json!([{ "actions": ["close_all"], "pattern": ".*close all.*" }]);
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
        Outcome::Followup { reply_to, actions } => {
            assert_eq!(reply_to.as_deref(), Some("m0"));
            actions
        }
        other => panic!("expected a follow-up, got {other:?}"),
    };
    assert_eq!(
        followup(&reply("Move SL to BE now")),
        [Action::MoveSlToEntry]
    );
    assert_eq!(
        followup(&reply("close 50% here")),
        [Action::ClosePartial(dec("50"))]
    );
    assert_eq!(
        followup(&reply("new SL 2352.5")),
        [Action::UpdateSl(dec("2352.5"))]
    );
    assert_eq!(followup(&reply("close all")), [Action::CloseAll]);
    assert_eq!(followup(&reply("cancelled")), [Action::Cancel]);

    assert_eq!(skipped(&t, &reply("close 150%")), SkipReason::InvalidNumber);
    assert_eq!(skipped(&t, &reply("close 0%")), SkipReason::InvalidNumber);
}

#[test]
fn two_matching_followups_are_ambiguous() {
    let mut v = style_a();
    v["followups"] = json!([
        { "actions": ["close_all"], "pattern": "close all" },
        { "actions": ["cancel"], "pattern": "close (?:all|everything)" }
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
        value["outcomes"][1]["outcome"]["followup"]["actions"][0]["close_partial"],
        "50"
    );
    assert_eq!(value["outcomes"][2]["outcome"]["skipped"], "no_match");
}

#[test]
fn template_validation_failures() {
    let mut v = style_a();
    v["entry_patterns"] = json!([r"(?P<side>buy) (?P<instrument>\w+) (?P<entry>\d+)"]);
    assert!(matches!(compile_err(&v), TemplateError::MissingGroup("sl")));

    let mut v = style_a();
    v["entry_patterns"] =
        json!([r"(?P<side>buy) (?P<instrument>\w+) sl (?P<sl>\d+) (?P<lots>\d+)"]);
    assert!(matches!(compile_err(&v), TemplateError::UnknownGroup(g) if g == "lots"));

    let mut v = style_a();
    v["instruments"]["BTCUSD"] = json!(["btc", "GOLD"]);
    assert!(matches!(compile_err(&v), TemplateError::DuplicateAlias(a) if a == "gold"));

    let mut v = style_a();
    v["entry_patterns"] = json!([format!("{}(?P<sl>x)", "a".repeat(MAX_PATTERN_BYTES))]);
    assert!(matches!(compile_err(&v), TemplateError::PatternTooLong));

    // Short source, huge program: caught by the size limit.
    let mut v = style_a();
    v["entry_patterns"] = json!([r"(?P<side>\w{100})(?P<instrument>\w{100})(?P<sl>\w{100})"]);
    assert!(matches!(compile_err(&v), TemplateError::Regex(_)));

    let mut v = style_a();
    v["entry_patterns"] = json!([
        r"(?P<side>buy) (?P<instrument>\w+) (?P<entry>\d+)-(?P<entry_low>\d+) sl (?P<sl>\d+)"
    ]);
    assert!(matches!(compile_err(&v), TemplateError::EntryGroups));

    let mut v = style_a();
    v["followups"] = json!([{ "actions": ["update_sl"], "pattern": "new sl" }]);
    assert!(matches!(compile_err(&v), TemplateError::MissingGroup("sl")));

    let mut v = style_a();
    v["followups"] = json!([{ "actions": ["close_all"], "pattern": r"close (?P<percent>\d+)" }]);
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
    v["followups"] = json!([{ "actions": ["open_hedge"], "pattern": "hedge" }]);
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
    v["entry_patterns"] = json!([
        r"(?P<side>long|short) #(?P<instrument>[a-z]+) entry (?P<entry>[0-9]+(?:\.[0-9]+)?) sl (?P<sl>[0-9]+(?:\.[0-9]+)?)(?: tp (?P<tp1>[0-9]+(?:\.[0-9]+)?))?"
    ]);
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
    v["followups"] = json!([{ "actions": ["close_all"], "pattern": "tp hit|" }]);
    assert!(matches!(compile_err(&v), TemplateError::MatchesEmpty));

    let mut v = style_a();
    v["entry_patterns"] = json!([r"(?:(?P<side>buy) (?P<instrument>[a-z]+) sl (?P<sl>[0-9]+))?"]);
    assert!(matches!(compile_err(&v), TemplateError::MatchesEmpty));
}

#[test]
fn a_pattern_that_can_match_without_text_is_refused() {
    // None of the first three matches "" itself.
    for pattern in [r"\b", r"\b(?:gold)?", r"(?:gold)?\b", "(?:gold)*", ""] {
        let mut v = style_a();
        v["entry_patterns"][0] = json!(pattern);
        assert!(
            matches!(compile_err(&v), TemplateError::MatchesEmpty),
            "{pattern}"
        );
    }
}

#[test]
fn followups_must_match_the_whole_message() {
    let mut v = style_a();
    v["followups"] = json!([{ "actions": ["close_all"], "pattern": "close" }]);
    let t = compile(&v);
    let m = reply("I would not close here yet");
    assert_eq!(skipped(&t, &m), SkipReason::NoMatch);
    assert!(matches!(t.parse(&reply("Close")), Outcome::Followup { .. }));

    // A pattern that closes the wrapper's group cannot escape the anchors.
    v["followups"] = json!([{ "actions": ["close_all"], "pattern": "a)|(?:close" }]);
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
    v["followups"] = json!([{ "actions": ["close_partial"], "pattern": "close half" }]);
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

// Card and free-form layouts with grouped thousands, two unordered entries
// and combined follow-ups.

const N: &str = "[0-9][0-9.,]*";

/// One template for a channel that posts both a card layout and a free-form
/// layout; the ticker may be named in an opening line instead of the card.
fn example() -> serde_json::Value {
    let card_tp = |i: u8| format!("(?: ╰ (?P<tp{i}>{N}) ?[₮$]?)");
    let free_tp = |i: u8| format!("(?: - (?P<tp{i}>{N}) ?[₮$]?)");
    let card = format!(
        r"(?:ticker:|limits on) (?P<instrument>[a-z0-9-]+) .*?direction: (?P<side>long|short)\b.*?entries: ╰ (?P<entry1>cmp|market price|{N}) ?[₮$]? ╰ (?P<entry2>{N}) ?[₮$]? .*?take profits?:{}{}?{}?{}?{}? .*?stop ?loss: (?P<sl>{N})",
        card_tp(1),
        card_tp(2),
        card_tp(3),
        card_tp(4),
        card_tp(5)
    );
    let free = format!(
        r"(?:ticker:|limits on) (?P<instrument>[a-z0-9-]+)\b.*?\b(?P<side>long|short)\b.*?\bentry:? (?:{N} ?[₮$]? \()?(?P<entry1>cmp|market price|{N})\)? ?[₮$]?.*?\bentry ?2:? (?P<entry2>{N}) ?[₮$]?.*?take profits?:?{}{}?{}?{}?{}? .*?\bsl:? (?P<sl>{N})",
        free_tp(1),
        free_tp(2),
        free_tp(3),
        free_tp(4),
        free_tp(5)
    );
    json!({
        "version": 1,
        "authors": [AUTHOR],
        "instruments": {
            "BTCUSDT": ["btc", "btcusdt", "btc-usd", "bitcoin"],
            "SOLUSDT": ["sol", "solana"]
        },
        "entry_patterns": [card, free],
        "side_words": { "buy": ["long"], "sell": ["short"] },
        "market_words": ["cmp", "market price", "market"],
        "followups": [
            {
                "actions": ["close_partial", "move_sl_to_entry"],
                "pattern": r"tp[0-9] here,? (?P<move_sl_to_entry>stops? to entry) \(closing (?P<percent>[0-9]+) ?%\)"
            },
            {
                "actions": ["close_partial", "move_sl_to_entry"],
                "pattern": r"trim (?P<percent>[0-9]+) ?%.*\b(?P<move_sl_to_entry>move sl to entry)!?"
            },
            {
                "actions": ["move_sl_to_entry"],
                "pattern": r"(?:tp[0-9] here,? )?(?:sl|stops?) to entry!?"
            },
            { "actions": ["move_sl_to_entry"], "pattern": r"trim some\b.*" }
        ],
        "decimal_separator": ".",
        "thousands_separator": ","
    })
}

fn card(first_entry: &str, tps: &[&str]) -> String {
    let tps: String = tps.iter().map(|tp| format!("╰ {tp} ₮\n")).collect();
    format!(
        "> **Ticker:** BTCUSDT\n> **Direction:** Long 🟢\n> **Leverage:** 3x to 20x\n\
         ** 📔 Entries:**\n╰ {first_entry}\n╰ 60,400 ₮\n\
         ** 🎯 Take Profits:**\n{tps}** 🔻 Stoploss:** 59,700 ₮"
    )
}

#[test]
fn card_with_two_unordered_entries_is_a_range() {
    let t = compile(&example());
    let i = intent(&t, &card("61,250 ₮", &["63,100.5", "64,800", "66,000"]));
    assert_eq!(
        i,
        Intent {
            instrument: "BTCUSDT".into(),
            side: Side::Buy,
            entry: EntryPrice::Range {
                low: dec("60400"),
                high: dec("61250")
            },
            sl: dec("59700"),
            tps: vec![dec("63100.5"), dec("64800"), dec("66000")],
        }
    );
}

#[test]
fn card_parses_two_and_three_take_profits() {
    let t = compile(&example());
    let two = intent(&t, &card("61,250 ₮", &["63,100", "64,800"]));
    assert_eq!(two.tps, vec![dec("63100"), dec("64800")]);
    let three = intent(&t, &card("61,250 ₮", &["63,100", "64,800", "66,000"]));
    assert_eq!(three.tps.len(), 3);
}

#[test]
fn market_word_entries() {
    let t = compile(&example());
    for first in ["CMP₮", "Market Price₮", "CMP", "cmp $", "61,250$"] {
        let i = intent(&t, &card(first, &["63,100"]));
        let expected = if first.starts_with('6') {
            EntryPrice::Range {
                low: dec("60400"),
                high: dec("61250"),
            }
        } else {
            EntryPrice::MarketAndLimit(dec("60400"))
        };
        assert_eq!(i.entry, expected, "{first}");
    }

    // A single market-word entry is a market order.
    let mut v = style_b();
    v["entry_patterns"] = json!([
        r"(?P<side>long|short) #(?P<instrument>[a-z]+) entry (?P<entry>cmp|[0-9.,]+) sl (?P<sl>[0-9.,]+)(?: tp (?P<tp1>[0-9.,]+))?"
    ]);
    v["market_words"] = json!(["cmp"]);
    let t = compile(&v);
    assert_eq!(
        intent(&t, "long #btc entry CMP sl 62500 tp 66000").entry,
        EntryPrice::Market
    );
}

#[test]
fn market_and_limit_checks_levels_against_the_limit() {
    let t = compile(&example());
    // Long with the stop above the limit entry.
    let text = card("CMP", &["63,100"]).replace("59,700", "60,500");
    assert_eq!(skipped(&t, &msg(&text)), SkipReason::InconsistentLevels);
}

#[test]
fn free_form_with_ticker_named_earlier() {
    let t = compile(&example());
    let text = "Placing limits on BTC\nShort 🔴\nEntry: 50,990$ (CMP)\nEntry2: 52,400\n\
                Take Profit:\n- 48,800\n- 47,000\n- 45,500\nSl: 53,400$";
    let i = intent(&t, text);
    assert_eq!(i.instrument, "BTCUSDT");
    assert_eq!(i.side, Side::Sell);
    assert_eq!(i.entry, EntryPrice::MarketAndLimit(dec("52400")));
    assert_eq!(i.sl, dec("53400"));
    assert_eq!(i.tps, vec![dec("48800"), dec("47000"), dec("45500")]);

    let text =
        "Ticker: solana\nLong\nEntry: 142.5\nEntry 2: 139\nTake Profit:\n- 150\n- 158.25\nSl: 134";
    let i = intent(&t, text);
    assert_eq!(i.instrument, "SOLUSDT");
    assert_eq!(
        i.entry,
        EntryPrice::Range {
            low: dec("139"),
            high: dec("142.5")
        }
    );
}

#[test]
fn missing_second_entry_is_no_match() {
    let mut v = style_b();
    v["entry_patterns"] = json!([
        r"(?P<side>long|short) #(?P<instrument>[a-z]+) entry (?P<entry1>cmp|[0-9.,]+)(?: / (?P<entry2>cmp|[0-9.,]+))? sl (?P<sl>[0-9.,]+)"
    ]);
    v["market_words"] = json!(["cmp"]);
    let t = compile(&v);
    assert_eq!(
        skipped(&t, &msg("long #btc entry cmp sl 62500")),
        SkipReason::NoMatch
    );
    assert_eq!(
        intent(&t, "long #btc entry cmp / 63000 sl 62500").entry,
        EntryPrice::MarketAndLimit(dec("63000"))
    );
    assert_eq!(
        skipped(&t, &msg("long #btc entry cmp / cmp sl 62500")),
        SkipReason::InconsistentLevels
    );
}

#[test]
fn thousands_separator_needs_strict_groups() {
    let p = |s| parse_number(s, '.', Some(','));
    assert_eq!(p("48,040"), Some(dec("48040")));
    assert_eq!(p("1,234,567.5"), Some(dec("1234567.5")));
    assert_eq!(p("48040"), Some(dec("48040")));
    for bad in [
        "4,80,40",
        "48,0400",
        ",480",
        "48,",
        "048,040",
        "1,234.5,6",
        "1,234.56,7",
    ] {
        assert_eq!(p(bad), None, "{bad:?}");
    }
    assert_eq!(parse_number("1.234,5", ',', Some('.')), Some(dec("1234.5")));
    assert_eq!(parse_number("48 040", '.', Some(' ')), Some(dec("48040")));
    // Without a thousands separator grouping stays rejected.
    assert_eq!(parse_number("48,040", '.', None), None);

    let mut v = example();
    v["thousands_separator"] = json!(".");
    assert!(matches!(
        compile_err(&v),
        TemplateError::Invalid("thousands_separator")
    ));
}

#[test]
fn grouped_number_prefix_capture_is_still_rejected() {
    let mut v = style_b();
    v["entry_patterns"] = json!([
        r"(?P<side>long|short) #(?P<instrument>[a-z]+) entry (?P<entry>[0-9]+).*? sl (?P<sl>[0-9][0-9.,]*)"
    ]);
    v["thousands_separator"] = json!(",");
    let t = compile(&v);
    assert_eq!(
        skipped(&t, &msg("long #btc entry 64,000 sl 62,500")),
        SkipReason::InvalidNumber
    );
    assert_eq!(
        intent(&t, "long #btc entry 64000 sl 62,500").sl,
        dec("62500")
    );

    // With spaces grouping thousands, a label digit is not part of the number
    // but a digit group is.
    let mut v = style_b();
    v["entry_patterns"] = json!([
        r"(?P<side>long|short) #(?P<instrument>[a-z]+) entry (?P<entry>[0-9][0-9 ]*[0-9]) sl (?:[0-9]+ )?(?P<sl>[0-9]+) tp1 (?P<tp1>[0-9][0-9 ]*[0-9])"
    ]);
    v["thousands_separator"] = json!(" ");
    let t = compile(&v);
    let i = intent(&t, "long #btc entry 64 000 sl 62500 tp1 66 000");
    assert_eq!(i.entry, EntryPrice::Limit(dec("64000")));
    assert_eq!(i.tps, vec![dec("66000")]);
    assert_eq!(
        skipped(&t, &msg("long #btc entry 64 000 sl 62 500 tp1 66 000")),
        SkipReason::InvalidNumber
    );
}

#[test]
fn followup_without_reply_has_no_reply_to() {
    let t = compile(&style_a());
    assert_eq!(
        t.parse(&msg("close all")),
        Outcome::Followup {
            reply_to: None,
            actions: vec![Action::CloseAll]
        }
    );
}

#[test]
fn combined_followup_actions() {
    let t = compile(&example());
    let actions = |text: &str| match t.parse(&msg(text)) {
        Outcome::Followup { actions, .. } => actions,
        other => panic!("expected a follow-up for {text:?}, got {other:?}"),
    };
    assert_eq!(
        actions("Tp1 here, stops to entry (closing 50%)"),
        [Action::ClosePartial(dec("50")), Action::MoveSlToEntry]
    );
    assert_eq!(
        actions("Trim 75% on this one and move sl to entry"),
        [Action::ClosePartial(dec("75")), Action::MoveSlToEntry]
    );
    assert_eq!(actions("Sl to entry!"), [Action::MoveSlToEntry]);
    assert_eq!(actions("Tp1 here, stops to entry"), [Action::MoveSlToEntry]);
    assert_eq!(actions("trim some here"), [Action::MoveSlToEntry]);
}

#[test]
fn close_partial_without_percent_does_not_close() {
    let mut v = style_a();
    v["followups"] = json!([{
        "actions": ["close_partial", "move_sl_to_entry"],
        "pattern": r"trim (?:(?P<percent>[0-9]+) ?%|some)(?: and (?P<move_sl_to_entry>move sl to entry))?"
    }]);
    let t = compile(&v);
    let actions = |text| match t.parse(&msg(text)) {
        Outcome::Followup { actions, .. } => actions,
        other => panic!("expected a follow-up, got {other:?}"),
    };
    assert_eq!(
        actions("trim some and move sl to entry"),
        [Action::MoveSlToEntry]
    );
    assert_eq!(skipped(&t, &msg("trim some")), SkipReason::NoMatch);
}

#[test]
fn followup_action_lists_are_validated() {
    let mut v = style_a();
    v["followups"] = json!([{ "actions": [], "pattern": "close" }]);
    assert!(matches!(compile_err(&v), TemplateError::Invalid(_)));

    v["followups"] = json!([{ "actions": ["close_all", "close_all"], "pattern": "close" }]);
    assert!(matches!(compile_err(&v), TemplateError::Invalid(_)));

    v["followups"] = json!([{
        "actions": ["close_partial", "update_sl"],
        "pattern": r"close (?P<percent>[0-9]+)%"
    }]);
    assert!(matches!(compile_err(&v), TemplateError::MissingGroup("sl")));
}

#[test]
fn entry_group_and_market_word_validation() {
    let mut v = style_b();
    v["entry_patterns"] =
        json!([r"(?P<side>long) (?P<instrument>[a-z]+) (?P<entry1>[0-9]+) sl (?P<sl>[0-9]+)"]);
    assert!(matches!(compile_err(&v), TemplateError::EntryGroups));

    let mut v = style_b();
    v["entry_patterns"] = json!([
        r"(?P<side>long) (?P<instrument>[a-z]+) (?P<entry>[0-9]+) (?P<entry1>[0-9]+) (?P<entry2>[0-9]+) sl (?P<sl>[0-9]+)"
    ]);
    assert!(matches!(compile_err(&v), TemplateError::EntryGroups));

    let mut v = style_b();
    v["market_words"] = json!(["cmp1"]);
    assert!(matches!(
        compile_err(&v),
        TemplateError::Invalid("market words")
    ));

    let mut v = style_b();
    v["entry_patterns"] = json!([]);
    assert!(matches!(compile_err(&v), TemplateError::Invalid(_)));
}

#[test]
fn two_entry_patterns_matching_is_ambiguous() {
    let mut v = style_b();
    let pattern = v["entry_patterns"][0].clone();
    v["entry_patterns"] = json!([
        pattern,
        r"(?P<side>long) #(?P<instrument>btc) entry (?P<entry>[0-9]+) sl (?P<sl>[0-9]+)"
    ]);
    let t = compile(&v);
    assert_eq!(
        skipped(&t, &msg("long #btc entry 64000 sl 62500")),
        SkipReason::Ambiguous
    );
}

// Regression tests from the second review.

#[test]
fn multi_action_patterns_emit_only_actions_in_the_message() {
    let mut v = style_a();
    v["followups"] = json!([{
        "actions": ["close_partial", "move_sl_to_entry"],
        "pattern": r"close (?P<percent>[0-9]+) ?%(?: and (?:move )?sl to entry)?"
    }]);
    assert!(matches!(
        compile_err(&v),
        TemplateError::MissingGroup("move_sl_to_entry")
    ));

    v["followups"] = json!([{
        "actions": ["close_partial", "move_sl_to_entry"],
        "pattern": r"close (?P<percent>[0-9]+) ?%(?: and (?P<move_sl_to_entry>(?:move )?sl to entry))?"
    }]);
    let t = compile(&v);
    let actions = |t: &CompiledTemplate, text| match t.parse(&msg(text)) {
        Outcome::Followup { actions, .. } => actions,
        other => panic!("expected a follow-up, got {other:?}"),
    };
    assert_eq!(actions(&t, "close 50%"), [Action::ClosePartial(dec("50"))]);
    assert_eq!(
        actions(&t, "close 50% and sl to entry"),
        [Action::ClosePartial(dec("50")), Action::MoveSlToEntry]
    );

    v["followups"] = json!([{ "actions": ["close_all", "cancel"], "pattern": "close all|cancel" }]);
    assert!(matches!(
        compile_err(&v),
        TemplateError::MissingGroup("close_all")
    ));
    v["followups"] = json!([{
        "actions": ["close_all", "cancel"],
        "pattern": "(?P<close_all>close all)|(?P<cancel>cancel)"
    }]);
    let t = compile(&v);
    assert_eq!(actions(&t, "cancel"), [Action::Cancel]);
}

#[test]
fn grouped_target_lists_are_not_one_number() {
    let template = |n: &str, decimal: &str, thousands: &str| {
        let mut v = style_b();
        v["entry_patterns"] = json!([format!(
            r"(?P<side>long) #(?P<instrument>[a-z]+) entry (?P<entry>{n}) sl (?P<sl>{n}) tp1? (?P<tp1>{n})"
        )]);
        v["decimal_separator"] = json!(decimal);
        v["thousands_separator"] = json!(thousands);
        compile(&v)
    };
    let t = template("[0-9](?:[0-9.,]*[0-9])?", ".", ",");
    let m = msg("long #btc entry 100 sl 90 tp 110,120,130");
    assert_eq!(skipped(&t, &m), SkipReason::InconsistentLevels);

    let t = template("[0-9](?:[0-9.,]*[0-9])?", ",", ".");
    let m = msg("long #btc entry 100 sl 90 tp 110.120.130");
    assert_eq!(skipped(&t, &m), SkipReason::InconsistentLevels);

    let t = template("[0-9](?:[0-9 ]*[0-9])?", ".", " ");
    for text in [
        "long #btc entry 64 000 sl 62 000 tp1 66 000 100",
        "long #btc entry 100 sl 90 tp1 110 120",
    ] {
        assert_eq!(
            skipped(&t, &msg(text)),
            SkipReason::InconsistentLevels,
            "{text}"
        );
    }
    assert_eq!(
        intent(&t, "long #btc entry 64 000 sl 62 000 tp1 66 000").tps,
        vec![dec("66000")]
    );
}

#[test]
fn market_word_inside_a_longer_word_is_not_market() {
    let mut v = style_b();
    v["entry_patterns"] = json!([
        r"(?P<side>long) #(?P<instrument>[a-z]+) entry (?P<entry>market|[0-9]+).*? sl (?P<sl>[0-9]+)"
    ]);
    v["market_words"] = json!(["market"]);
    let t = compile(&v);
    assert_eq!(
        skipped(&t, &msg("long #btc entry marketing 64000 sl 62000")),
        SkipReason::NoMatch
    );
    assert_eq!(
        intent(&t, "long #btc entry market sl 62000").entry,
        EntryPrice::Market
    );

    v["market_words"] = json!(["-"]);
    assert!(matches!(
        compile_err(&v),
        TemplateError::Invalid("market words")
    ));
}

#[test]
fn tp1_hit_and_trim_some_are_actions_of_their_own() {
    let mut v = style_a();
    v["followups"] = json!([
        { "actions": ["trim_some"], "pattern": "trim some" },
        {
            "actions": ["tp1_hit", "close_partial"],
            "pattern": r"(?P<tp1_hit>tp1 hit)(?: close (?P<percent>[0-9]+) ?%)?"
        }
    ]);
    let t = compile(&v);
    let actions = |text| match t.parse(&msg(text)) {
        Outcome::Followup { actions, .. } => actions,
        other => panic!("expected a follow-up, got {other:?}"),
    };
    assert_eq!(actions("trim some"), [Action::TrimSome]);
    assert_eq!(actions("tp1 hit"), [Action::Tp1Hit]);
    assert_eq!(
        actions("tp1 hit close 50%"),
        [Action::Tp1Hit, Action::ClosePartial(dec("50"))]
    );

    v["followups"] = json!([{
        "actions": ["tp1_hit", "trim_some"], "pattern": "(?P<tp1_hit>tp1 hit)|trim some"
    }]);
    assert!(matches!(
        compile_err(&v),
        TemplateError::MissingGroup("trim_some")
    ));
}

#[test]
fn actions_are_read_back_strictly() {
    let all = [
        Action::MoveSlToEntry,
        Action::CloseAll,
        Action::ClosePartial(dec("50")),
        Action::UpdateSl(dec("2352.5")),
        Action::Cancel,
        Action::Tp1Hit,
        Action::TrimSome,
    ];
    let text = serde_json::to_string(&all).unwrap();
    assert_eq!(
        text,
        r#"["move_sl_to_entry","close_all",{"close_partial":"50"},{"update_sl":"2352.5"},"cancel","tp1_hit","trim_some"]"#
    );
    assert_eq!(serde_json::from_str::<Vec<Action>>(&text).unwrap(), all);
    for bad in [
        r#""open""#,
        r#"{"update_sl":"1","extra":true}"#,
        r#"{"update_sl":{"price":"1"}}"#,
        r#"{"close_all":"50"}"#,
        r#""close_partial""#,
    ] {
        assert!(serde_json::from_str::<Action>(bad).is_err(), "{bad}");
    }
}
