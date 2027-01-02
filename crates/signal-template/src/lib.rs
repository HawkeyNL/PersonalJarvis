//! Deterministic per-channel trading-signal templates.
//!
//! A template is JSON that an owner reviewed and approved. It says which
//! authors to trust, which instruments exist under which names, and which
//! regular expressions recognise an entry signal or a follow-up. Parsing is
//! pure and deterministic: no model runs at parse time, and nothing here does
//! I/O, risk sizing or order handling. Prices are `Decimal`, never floats.
//!
//! # Writing patterns
//!
//! Patterns run case-insensitively on the normalised message (NFKC, invisible
//! characters dropped, markdown emphasis characters turned into spaces):
//! - Line breaks collapse to single spaces, so the message is one line and
//!   `^`, `$` and `\n` refer to the whole message.
//! - Use ASCII classes such as `[0-9]`, `[a-z]` and `[ ]` rather than `\d`,
//!   `\w` and `\s`: their Unicode case-insensitive forms quickly exceed the
//!   regex size limit.
//! - No pattern may match the empty string.
//! - Entry patterns may match anywhere, but exactly one match of one entry
//!   pattern per message is accepted. Use several entry patterns for a
//!   channel that posts in several layouts: one regex cannot reuse a group
//!   name across alternatives.
//! - An entry pattern names its entry price with `entry` (one price),
//!   `entry_low` + `entry_high` (a range), `entry1` + `entry2` (two prices in
//!   any order, sorted into a range), or none of them (a market order). When a
//!   pattern has entry groups, each must take part in the match; a missing
//!   price never turns into a market order.
//! - `entry` and `entry1`/`entry2` may capture one of the template's
//!   `market_words` instead of a number: a single market word is a market
//!   order, a market word next to a price is [`EntryPrice::MarketAndLimit`].
//! - Numbers use the template's `decimal_separator` and, when set, its
//!   `thousands_separator` in strict groups of three digits (`48,040`,
//!   `1,234,567.5`). A capture that is only part of a longer number is
//!   rejected.
//! - A follow-up pattern must match the whole message: it is compiled as
//!   `^(?:pattern)$`. One pattern may stand for several actions, such as a
//!   partial close plus moving the stop to entry; it then needs a named group
//!   per action (`percent`, `sl`, `move_sl_to_entry`, `close_all`, `cancel`)
//!   and returns only the actions whose group took part.
//! - All levels of a signal must lie within a factor of 100 of each other, so
//!   a target list such as `110,120,130` cannot pass as one grouped number.
//!
//! # Example
//!
//! A card-style layout with two unordered entries, one of which may be the
//! current market price, and a variable number of take-profits:
//!
//! ```
//! use jarvis_signal_template::{EntryPrice, Message, Outcome, Template};
//!
//! let n = "[0-9][0-9.,]*"; // one price; the engine checks it strictly
//! let tp = |i: u8| format!("(?: ╰ (?P<tp{i}>{n}) ?[₮$]?)?");
//! let card = format!(
//!     "ticker: (?P<instrument>[a-z0-9-]+) .*?direction: (?P<side>long|short)\\b\
//!      .*?entries: ╰ (?P<entry1>cmp|market price|{n}) ?[₮$]? ╰ (?P<entry2>{n}) ?[₮$]?\
//!      .*?take profits?:{}{}{}{}{} .*?stop ?loss: (?P<sl>{n})",
//!     tp(1), tp(2), tp(3), tp(4), tp(5),
//! );
//! let template = serde_json::json!({
//!     "version": 1,
//!     "authors": ["1001"],
//!     "instruments": { "BTCUSDT": ["btc", "btcusdt", "btc-usd", "bitcoin"] },
//!     "entry_patterns": [card],
//!     "side_words": { "buy": ["long"], "sell": ["short"] },
//!     "market_words": ["cmp", "market price"],
//!     "decimal_separator": ".",
//!     "thousands_separator": ","
//! });
//! let template = Template::compile(&template.to_string()).unwrap();
//!
//! let text = "> **Ticker:** BTCUSDT\n> **Direction:** Long 🟢\n\
//!             ** Entries:**\n╰ CMP₮\n╰ 61,200 ₮\n\
//!             ** Take Profits:**\n╰ 64,000 ₮\n╰ 66,500.5 ₮\n\
//!             ** Stoploss:** 59,800 ₮";
//! let message = Message {
//!     id: "1".into(),
//!     author_id: "1001".into(),
//!     text: text.into(),
//!     reply_to: None,
//!     has_attachments: false,
//! };
//! let Outcome::Entry(intent) = template.parse(&message) else { panic!() };
//! assert_eq!(intent.instrument, "BTCUSDT");
//! assert_eq!(intent.entry, EntryPrice::MarketAndLimit("61200".parse().unwrap()));
//! assert_eq!(intent.tps.len(), 2);
//! ```

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use regex::{Captures, Match, Regex, RegexBuilder};
use rust_decimal::Decimal;
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

/// Characters dropped before matching: controls, format characters (bidi
/// controls, zero-width characters, tag characters) and every other default
/// ignorable code point (Hangul fillers, variation selectors and so on).
static INVISIBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{Cc}\p{Cf}\p{Default_Ignorable_Code_Point}]+").expect("static pattern")
});
static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{M}").expect("static pattern"));

#[cfg(test)]
mod tests;

/// Largest template JSON accepted by [`Template::compile`].
pub const MAX_TEMPLATE_BYTES: usize = 64 * 1024;
/// Longest regex source accepted, in bytes.
pub const MAX_PATTERN_BYTES: usize = 2 * 1024;
/// Compiled program and lazy-DFA cache limit for each regex.
pub const REGEX_SIZE_LIMIT: usize = 256 * 1024;
/// Longest message text parsed, in bytes, before and after normalisation.
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024;
/// Most digits a price or percentage may have, integer and fraction together.
pub const MAX_DIGITS: usize = 18;
/// Most fraction digits a price or percentage may have.
pub const MAX_FRACTION_DIGITS: usize = 10;

const MAX_AUTHORS: usize = 50;
const MAX_AUTHOR_ID_LEN: usize = 32;
const MAX_INSTRUMENTS: usize = 50;
const MAX_ALIASES: usize = 20;
const MAX_WORDS: usize = 10;
const MAX_WORD_CHARS: usize = 32;
const MAX_FOLLOWUPS: usize = 10;
const MAX_ENTRY_PATTERNS: usize = 5;
/// Largest allowed ratio between the highest and lowest level of a signal.
/// Real levels sit close together; a list such as `110,120,130` read as one
/// grouped number does not.
const MAX_LEVEL_RATIO: u32 = 100;

const ENTRY_GROUPS: [&str; 13] = [
    "side",
    "instrument",
    "sl",
    "entry",
    "entry_low",
    "entry_high",
    "entry1",
    "entry2",
    "tp1",
    "tp2",
    "tp3",
    "tp4",
    "tp5",
];
const TP_GROUPS: [&str; 5] = ["tp1", "tp2", "tp3", "tp4", "tp5"];

/// The approved template as stored and reviewed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    /// Must be `1`.
    pub version: u32,
    /// Author ids whose messages are parsed; every other author is skipped.
    pub authors: Vec<String>,
    /// Canonical instrument (e.g. `XAUUSD`) to the names used in messages.
    /// Aliases and side words must be ASCII.
    #[serde(deserialize_with = "unique_keys")]
    pub instruments: BTreeMap<String, Vec<String>>,
    /// One pattern per message layout the channel uses.
    pub entry_patterns: Vec<String>,
    pub side_words: SideWords,
    /// Words an entry group may capture instead of a price to mean "at the
    /// current market price", e.g. `cmp`. ASCII, no digits.
    #[serde(default)]
    pub market_words: Vec<String>,
    #[serde(default)]
    pub followups: Vec<FollowupPattern>,
    pub decimal_separator: DecimalSeparator,
    /// Off by default. Must differ from `decimal_separator`.
    #[serde(default)]
    pub thousands_separator: Option<ThousandsSeparator>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SideWords {
    pub buy: Vec<String>,
    pub sell: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowupPattern {
    /// What the message asks for, in order; each action at most once. With
    /// more than one action the pattern needs a named group per action (see
    /// [`FollowupAction`]), and only actions whose group took part are
    /// returned.
    pub actions: Vec<FollowupAction>,
    /// Must match the whole normalised message: compiled as `^(?:pattern)$`.
    pub pattern: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowupAction {
    /// Group `move_sl_to_entry`, required only in a multi-action pattern.
    MoveSlToEntry,
    /// Group `close_all`, required only in a multi-action pattern.
    CloseAll,
    /// The pattern must capture `percent`.
    ClosePartial,
    /// The pattern must capture `sl`.
    UpdateSl,
    /// Group `cancel`, required only in a multi-action pattern.
    Cancel,
    /// Group `tp1_hit`, required only in a multi-action pattern.
    Tp1Hit,
    /// Group `trim_some`, required only in a multi-action pattern.
    TrimSome,
}

impl FollowupAction {
    /// The named group that carries this action's wording or value.
    fn group(self) -> &'static str {
        match self {
            FollowupAction::MoveSlToEntry => "move_sl_to_entry",
            FollowupAction::CloseAll => "close_all",
            FollowupAction::ClosePartial => "percent",
            FollowupAction::UpdateSl => "sl",
            FollowupAction::Cancel => "cancel",
            FollowupAction::Tp1Hit => "tp1_hit",
            FollowupAction::TrimSome => "trim_some",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecimalSeparator {
    #[serde(rename = ".")]
    Dot,
    #[serde(rename = ",")]
    Comma,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThousandsSeparator {
    #[serde(rename = ",")]
    Comma,
    #[serde(rename = ".")]
    Dot,
    #[serde(rename = " ")]
    Space,
}

#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    #[error("template is larger than {MAX_TEMPLATE_BYTES} bytes")]
    TooLarge,
    #[error("invalid template JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported template version")]
    UnsupportedVersion,
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error("too many {0}")]
    TooMany(&'static str),
    #[error("alias {0:?} is used more than once")]
    DuplicateAlias(String),
    #[error("pattern is longer than {MAX_PATTERN_BYTES} bytes")]
    PatternTooLong,
    #[error("pattern can match without any text")]
    MatchesEmpty,
    #[error("invalid pattern: {0}")]
    Regex(#[from] regex::Error),
    #[error("pattern is missing group {0:?}")]
    MissingGroup(&'static str),
    #[error("pattern has unknown group {0:?}")]
    UnknownGroup(String),
    #[error(
        "entry groups must be `entry`, `entry_low` + `entry_high`, `entry1` + `entry2`, or none"
    )]
    EntryGroups,
}

/// One chat message as the caller received it.
#[derive(Debug, Clone)]
pub struct Message {
    pub id: String,
    pub author_id: String,
    pub text: String,
    /// The id of the message this one replies to, if any.
    pub reply_to: Option<String>,
    pub has_attachments: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum EntryPrice {
    Market,
    Limit(Decimal),
    Range {
        low: Decimal,
        high: Decimal,
    },
    /// Enter part at the market price and part at a limit. The levels are
    /// checked against the limit price only, as for [`EntryPrice::Limit`]:
    /// the market price is unknown here.
    MarketAndLimit(Decimal),
}

/// A parsed entry signal. Not an order: sizing and risk checks happen later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub instrument: String,
    pub side: Side,
    pub entry: EntryPrice,
    pub sl: Decimal,
    pub tps: Vec<Decimal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    AuthorNotAllowed,
    TooLong,
    NoMatch,
    /// More than one match among all entry and follow-up patterns.
    Ambiguous,
    UnknownInstrument,
    /// No pattern matched and the message carries attachments.
    ImageOnly,
    InvalidNumber,
    InconsistentLevels,
    /// A forward, whose text the caller does not have. Never set here: the
    /// caller replaces the outcome of an allowed author's forward with it.
    Forwarded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Entry(Intent),
    /// Applies to an earlier signal. `reply_to` is set when the message
    /// replies to one; linking it to a trade is the caller's job.
    Followup {
        reply_to: Option<String>,
        actions: Vec<Action>,
    },
    Skipped(SkipReason),
}

/// One parsed follow-up action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    MoveSlToEntry,
    CloseAll,
    /// Close this percentage of the position, `0 < percent <= 100`.
    ClosePartial(Decimal),
    UpdateSl(Decimal),
    Cancel,
    /// The message says TP1 was reached.
    Tp1Hit,
    /// "Trim some" without a percentage; the mandate says what that means.
    TrimSome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageOutcome {
    pub message_id: String,
    pub outcome: Outcome,
}

/// What a template would have done with a batch of past messages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub entries: usize,
    pub followups: usize,
    pub skipped: BTreeMap<SkipReason, usize>,
    pub outcomes: Vec<MessageOutcome>,
}

/// A validated template, ready to parse messages.
#[derive(Debug, Clone)]
pub struct CompiledTemplate {
    authors: Vec<String>,
    /// Normalised, lower-case alias to canonical instrument.
    aliases: HashMap<String, String>,
    /// Normalised, lower-case side word to side.
    sides: HashMap<String, Side>,
    entries: Vec<(Regex, EntryKind)>,
    /// Normalised, lower-case market words.
    market_words: Vec<String>,
    followups: Vec<(Vec<FollowupAction>, Regex)>,
    decimal: char,
    thousands: Option<char>,
}

/// Which entry groups a pattern has; every match must fill them.
#[derive(Debug, Clone, Copy)]
enum EntryKind {
    Market,
    Single,
    Range,
    Pair,
}

impl Template {
    /// Parses and validates template JSON. Fails closed on anything unexpected.
    pub fn compile(json: &str) -> Result<CompiledTemplate, TemplateError> {
        if json.len() > MAX_TEMPLATE_BYTES {
            return Err(TemplateError::TooLarge);
        }
        let template: Template = serde_json::from_str(json)?;
        template.validate()
    }

    fn validate(self) -> Result<CompiledTemplate, TemplateError> {
        if self.version != 1 {
            return Err(TemplateError::UnsupportedVersion);
        }

        if self.authors.is_empty() {
            return Err(TemplateError::Invalid("authors: list is empty"));
        }
        if self.authors.len() > MAX_AUTHORS {
            return Err(TemplateError::TooMany("authors"));
        }
        for id in &self.authors {
            if id.is_empty()
                || id.len() > MAX_AUTHOR_ID_LEN
                || !id.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(TemplateError::Invalid("author id"));
            }
        }

        if self.instruments.is_empty() {
            return Err(TemplateError::Invalid("instruments: map is empty"));
        }
        if self.instruments.len() > MAX_INSTRUMENTS {
            return Err(TemplateError::TooMany("instruments"));
        }
        let mut aliases = HashMap::new();
        for (canonical, names) in &self.instruments {
            let valid = (2..=15).contains(&canonical.len())
                && canonical
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
            if !valid {
                return Err(TemplateError::Invalid("instrument"));
            }
            for alias in words(names, MAX_ALIASES, "aliases")? {
                if aliases.insert(alias.clone(), canonical.clone()).is_some() {
                    return Err(TemplateError::DuplicateAlias(alias));
                }
            }
        }

        let mut sides = HashMap::new();
        for (list, side) in [
            (&self.side_words.buy, Side::Buy),
            (&self.side_words.sell, Side::Sell),
        ] {
            for word in words(list, MAX_WORDS, "side words")? {
                if sides.insert(word, side).is_some() {
                    return Err(TemplateError::Invalid("side words: duplicate word"));
                }
            }
        }

        if self.entry_patterns.is_empty() {
            return Err(TemplateError::Invalid("entry_patterns: list is empty"));
        }
        if self.entry_patterns.len() > MAX_ENTRY_PATTERNS {
            return Err(TemplateError::TooMany("entry patterns"));
        }
        let mut entries = Vec::with_capacity(self.entry_patterns.len());
        for pattern in &self.entry_patterns {
            let regex = build_regex(pattern)?;
            check_groups(&regex, &ENTRY_GROUPS)?;
            for required in ["side", "instrument", "sl"] {
                if !has_group(&regex, required) {
                    return Err(TemplateError::MissingGroup(required));
                }
            }
            let has = |name| has_group(&regex, name);
            let kind = match (
                has("entry"),
                has("entry_low") || has("entry_high"),
                has("entry1") || has("entry2"),
            ) {
                (false, false, false) => EntryKind::Market,
                (true, false, false) => EntryKind::Single,
                (false, true, false) if has("entry_low") && has("entry_high") => EntryKind::Range,
                (false, false, true) if has("entry1") && has("entry2") => EntryKind::Pair,
                _ => return Err(TemplateError::EntryGroups),
            };
            entries.push((regex, kind));
        }

        let market_words = if self.market_words.is_empty() {
            Vec::new()
        } else {
            words(&self.market_words, MAX_WORDS, "market words")?
        };
        if market_words.iter().any(|w| {
            w.bytes().any(|b| b.is_ascii_digit()) || !w.bytes().any(|b| b.is_ascii_alphabetic())
        }) {
            return Err(TemplateError::Invalid("market words"));
        }

        let decimal = match self.decimal_separator {
            DecimalSeparator::Dot => '.',
            DecimalSeparator::Comma => ',',
        };
        let thousands = self.thousands_separator.map(|t| match t {
            ThousandsSeparator::Comma => ',',
            ThousandsSeparator::Dot => '.',
            ThousandsSeparator::Space => ' ',
        });
        if thousands == Some(decimal) {
            return Err(TemplateError::Invalid("thousands_separator"));
        }

        if self.followups.len() > MAX_FOLLOWUPS {
            return Err(TemplateError::TooMany("followups"));
        }
        let mut followups = Vec::with_capacity(self.followups.len());
        for followup in &self.followups {
            // Compiling the pattern on its own first proves its groups are
            // balanced, so it cannot break out of the anchoring wrapper.
            let regex = build_regex(&followup.pattern)?;
            let actions = &followup.actions;
            if actions.is_empty() {
                return Err(TemplateError::Invalid("followup actions: list is empty"));
            }
            if (1..actions.len()).any(|i| actions[..i].contains(&actions[i])) {
                return Err(TemplateError::Invalid("followup actions: duplicate action"));
            }
            // A single action needs only its value group; several actions each
            // need their own group so that one is never emitted without its
            // wording in the message.
            let required: Vec<&'static str> = actions
                .iter()
                .map(|action| action.group())
                .filter(|group| actions.len() > 1 || matches!(*group, "percent" | "sl"))
                .collect();
            check_groups(&regex, &required)?;
            for group in required {
                if !has_group(&regex, group) {
                    return Err(TemplateError::MissingGroup(group));
                }
            }
            let anchored = build_regex(&format!("^(?:{})$", followup.pattern))?;
            followups.push((actions.clone(), anchored));
        }

        Ok(CompiledTemplate {
            authors: self.authors,
            aliases,
            sides,
            entries,
            market_words,
            followups,
            decimal,
            thousands,
        })
    }
}

/// Normalises a non-empty, bounded word list to lower-case lookup keys.
/// Words must be ASCII so that look-alike letters from other scripts cannot
/// slip past the duplicate check.
fn words(list: &[String], max: usize, what: &'static str) -> Result<Vec<String>, TemplateError> {
    if list.is_empty() {
        return Err(TemplateError::Invalid(what));
    }
    if list.len() > max {
        return Err(TemplateError::TooMany(what));
    }
    list.iter()
        .map(|word| {
            let key = normalize(word).to_ascii_lowercase();
            if key.is_empty() || !key.is_ascii() || key.len() > MAX_WORD_CHARS {
                Err(TemplateError::Invalid(what))
            } else {
                Ok(key)
            }
        })
        .collect()
}

fn build_regex(pattern: &str) -> Result<Regex, TemplateError> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(TemplateError::PatternTooLong);
    }
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()?;
    // Also a pattern that is only empty somewhere in a text, such as `\b`: it
    // carries no signal and matches at every position, which is slow.
    let shortest = regex_syntax::parse(pattern)
        .ok()
        .and_then(|hir| hir.properties().minimum_len());
    if shortest.unwrap_or(0) == 0 {
        return Err(TemplateError::MatchesEmpty);
    }
    Ok(regex)
}

fn check_groups(regex: &Regex, allowed: &[&str]) -> Result<(), TemplateError> {
    match regex
        .capture_names()
        .flatten()
        .find(|n| !allowed.contains(n))
    {
        Some(name) => Err(TemplateError::UnknownGroup(name.to_owned())),
        None => Ok(()),
    }
}

fn has_group(regex: &Regex, name: &str) -> bool {
    regex.capture_names().flatten().any(|n| n == name)
}

/// Rejects a JSON object that repeats a key instead of silently keeping the
/// last value.
fn unique_keys<'de, D>(deserializer: D) -> Result<BTreeMap<String, Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct UniqueKeys;

    impl<'de> Visitor<'de> for UniqueKeys {
        type Value = BTreeMap<String, Vec<String>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map of instruments to alias lists")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, Vec<String>>()? {
                if out.contains_key(&key) {
                    return Err(de::Error::custom(format!("duplicate instrument {key:?}")));
                }
                out.insert(key, value);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(UniqueKeys)
}

/// Normalises text before matching so that look-alike tricks cannot change
/// what a pattern sees:
/// - NFKC folds compatibility forms (full-width letters and digits, ligatures,
///   styled maths letters) to their plain forms. It does not map letters of
///   other scripts, so a Cyrillic look-alike instrument stays unknown.
/// - Markdown emphasis characters become spaces, so `**BUY**` reads as `BUY`
///   and `2010|2020` stays two numbers instead of becoming `20102020`.
/// - Controls, format characters (zero-width, bidi, tag characters) and other
///   default-ignorable code points are dropped: they could split a word so a
///   pattern misses it, or make the displayed text differ from what is parsed.
/// - Whitespace runs collapse to one space, line breaks included.
fn normalize(text: &str) -> String {
    let spaced: String = text
        .nfkc()
        .map(|c| match c {
            '*' | '_' | '~' | '`' | '|' => ' ',
            c if c.is_whitespace() => ' ',
            c => c,
        })
        .collect();
    let visible = INVISIBLE.replace_all(&spaced, "");
    visible.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parses a price or percentage strictly: ASCII digits, at most one decimal
/// separator and, only when the template sets one, a thousands separator in
/// strict groups of three. Anything else, such as `1,234.5` without a
/// thousands separator or `4,80,40` with one, is rejected instead of guessed.
fn parse_number(text: &str, decimal: char, thousands: Option<char>) -> Option<Decimal> {
    let (int, frac) = match text.split_once(decimal) {
        Some((_, "")) => return None,
        Some((int, frac)) => (int, frac),
        None => (text, ""),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let int = match thousands {
        Some(sep) if int.contains(sep) => {
            let mut groups = int.split(sep);
            let first = groups.next().unwrap_or_default();
            if !digits(first) || first.len() > 3 || first.starts_with('0') {
                return None;
            }
            let mut joined = first.to_owned();
            for group in groups {
                if group.len() != 3 || !digits(group) {
                    return None;
                }
                joined.push_str(group);
            }
            joined
        }
        _ => int.to_owned(),
    };
    if !digits(&int)
        || !(frac.is_empty() || digits(frac))
        || int.len() + frac.len() > MAX_DIGITS
        || frac.len() > MAX_FRACTION_DIGITS
    {
        return None;
    }
    if frac.is_empty() {
        Decimal::from_str(&int).ok()
    } else {
        Decimal::from_str(&format!("{int}.{frac}")).ok()
    }
}

impl CompiledTemplate {
    pub fn parse(&self, message: &Message) -> Outcome {
        match self.parse_inner(message) {
            Ok(outcome) => outcome,
            Err(reason) => Outcome::Skipped(reason),
        }
    }

    pub fn replay(&self, messages: &[Message]) -> Report {
        let mut report = Report::default();
        for message in messages {
            let outcome = self.parse(message);
            match &outcome {
                Outcome::Entry(_) => report.entries += 1,
                Outcome::Followup { .. } => report.followups += 1,
                Outcome::Skipped(reason) => *report.skipped.entry(*reason).or_default() += 1,
            }
            report.outcomes.push(MessageOutcome {
                message_id: message.id.clone(),
                outcome,
            });
        }
        report
    }

    fn parse_inner(&self, message: &Message) -> Result<Outcome, SkipReason> {
        if !self.authors.contains(&message.author_id) {
            return Err(SkipReason::AuthorNotAllowed);
        }
        if message.text.len() > MAX_MESSAGE_BYTES {
            return Err(SkipReason::TooLong);
        }
        let text = normalize(&message.text);
        if text.len() > MAX_MESSAGE_BYTES {
            return Err(SkipReason::TooLong);
        }

        // Zero-length matches carry no signal and are ignored.
        let non_empty = |caps: &Captures<'_>| caps.get(0).is_some_and(|m| !m.is_empty());
        let text = text.as_str();
        let mut entries = self.entries.iter().flat_map(|(regex, kind)| {
            regex
                .captures_iter(text)
                .filter(non_empty)
                .map(move |caps| (*kind, caps))
        });
        let entry = entries.next();
        if entries.next().is_some() {
            return Err(SkipReason::Ambiguous);
        }
        let mut followups = self.followups.iter().filter_map(|(actions, regex)| {
            regex
                .captures(text)
                .filter(non_empty)
                .map(|caps| (actions, caps))
        });
        let followup = followups.next();
        if followups.next().is_some() {
            return Err(SkipReason::Ambiguous);
        }

        match (entry, followup) {
            (Some(_), Some(_)) => Err(SkipReason::Ambiguous),
            (Some((kind, caps)), None) => self.entry(text, kind, &caps).map(Outcome::Entry),
            (None, Some((actions, caps))) => Ok(Outcome::Followup {
                reply_to: message.reply_to.clone(),
                actions: self.actions(text, actions, &caps)?,
            }),
            (None, None) if message.has_attachments => Err(SkipReason::ImageOnly),
            (None, None) => Err(SkipReason::NoMatch),
        }
    }

    fn actions(
        &self,
        text: &str,
        actions: &[FollowupAction],
        caps: &Captures<'_>,
    ) -> Result<Vec<Action>, SkipReason> {
        let mut parsed = Vec::with_capacity(actions.len());
        for action in actions {
            let found = caps.name(action.group());
            // In a multi-action pattern, an action whose group did not take
            // part is not in the message.
            if actions.len() > 1 && found.is_none() {
                continue;
            }
            let value = || found.ok_or(SkipReason::NoMatch);
            parsed.push(match action {
                FollowupAction::MoveSlToEntry => Action::MoveSlToEntry,
                FollowupAction::CloseAll => Action::CloseAll,
                FollowupAction::Cancel => Action::Cancel,
                FollowupAction::Tp1Hit => Action::Tp1Hit,
                FollowupAction::TrimSome => Action::TrimSome,
                FollowupAction::ClosePartial => {
                    let percent = self.number(text, value()?)?;
                    if percent <= Decimal::ZERO || percent > Decimal::ONE_HUNDRED {
                        return Err(SkipReason::InvalidNumber);
                    }
                    Action::ClosePartial(percent)
                }
                FollowupAction::UpdateSl => {
                    let sl = self.number(text, value()?)?;
                    if sl <= Decimal::ZERO {
                        return Err(SkipReason::InconsistentLevels);
                    }
                    Action::UpdateSl(sl)
                }
            });
        }
        if parsed.is_empty() {
            return Err(SkipReason::NoMatch);
        }
        Ok(parsed)
    }

    fn entry(
        &self,
        text: &str,
        kind: EntryKind,
        caps: &Captures<'_>,
    ) -> Result<Intent, SkipReason> {
        let group = |name| caps.name(name).ok_or(SkipReason::NoMatch);
        let side = *self
            .sides
            .get(&group("side")?.as_str().to_lowercase())
            .ok_or(SkipReason::NoMatch)?;
        let instrument = self
            .aliases
            .get(&group("instrument")?.as_str().to_lowercase())
            .ok_or(SkipReason::UnknownInstrument)?
            .clone();
        let sl = self.number(text, group("sl")?)?;
        // Every entry group the pattern has must be filled: a missing price
        // never turns into a market order.
        let entry = match kind {
            EntryKind::Market => EntryPrice::Market,
            EntryKind::Single => match self.price(text, group("entry")?)? {
                None => EntryPrice::Market,
                Some(price) => EntryPrice::Limit(price),
            },
            EntryKind::Range => EntryPrice::Range {
                low: self.number(text, group("entry_low")?)?,
                high: self.number(text, group("entry_high")?)?,
            },
            EntryKind::Pair => match (
                self.price(text, group("entry1")?)?,
                self.price(text, group("entry2")?)?,
            ) {
                (Some(a), Some(b)) => EntryPrice::Range {
                    low: a.min(b),
                    high: a.max(b),
                },
                (None, Some(price)) | (Some(price), None) => EntryPrice::MarketAndLimit(price),
                (None, None) => return Err(SkipReason::InconsistentLevels),
            },
        };
        let tps = TP_GROUPS
            .iter()
            .filter_map(|name| caps.name(name))
            .map(|tp| self.number(text, tp))
            .collect::<Result<Vec<_>, _>>()?;

        let intent = Intent {
            instrument,
            side,
            entry,
            sl,
            tps,
        };
        if levels_consistent(&intent) {
            Ok(intent)
        } else {
            Err(SkipReason::InconsistentLevels)
        }
    }

    /// A captured entry price: `None` for a market word, else the number.
    fn price(&self, text: &str, found: Match<'_>) -> Result<Option<Decimal>, SkipReason> {
        let word = found.as_str().to_lowercase();
        if self.market_words.contains(&word) {
            // `market` out of `marketing` is not a market word.
            let before = text[..found.start()].chars().next_back();
            let after = text[found.end()..].chars().next();
            if before.is_some_and(char::is_alphanumeric) || after.is_some_and(char::is_alphanumeric)
            {
                return Err(SkipReason::NoMatch);
            }
            Ok(None)
        } else {
            self.number(text, found).map(Some)
        }
    }

    /// Parses a captured number, refusing a capture that is only part of a
    /// longer number (`1` out of `1,990`, `19` out of `19\u{301}90`).
    fn number(&self, text: &str, found: Match<'_>) -> Result<Decimal, SkipReason> {
        let mut after = text[found.end()..].chars();
        let next = after.next();
        // A letter right after the capture (`19O0`, `199l`) may be a
        // look-alike digit; a label before it (`SL1990`) is fine.
        if continues_before(&text[..found.start()], self.thousands)
            || continues_number(next, after.next(), self.thousands)
            || next.is_some_and(char::is_alphanumeric)
        {
            return Err(SkipReason::InvalidNumber);
        }
        parse_number(found.as_str(), self.decimal, self.thousands).ok_or(SkipReason::InvalidNumber)
    }
}

/// Whether `next`, the character beside a captured number, followed by
/// `then`, shows the number goes on: a digit, a combining mark, or a
/// separator (`.`, `,`, `'`, `\u{2019}`, or a space when spaces group
/// thousands) with a digit behind it.
fn continues_number(next: Option<char>, then: Option<char>, thousands: Option<char>) -> bool {
    match next {
        Some('.' | ',' | '\'' | '\u{2019}') => then.is_some_and(char::is_numeric),
        Some(' ') => thousands == Some(' ') && then.is_some_and(char::is_numeric),
        Some(c) => c.is_numeric() || MARK.is_match(c.encode_utf8(&mut [0; 4])),
        None => false,
    }
}

/// Like [`continues_number`] for the text before a capture. With space as
/// the thousands separator, digits before the space only continue the number
/// when they are not the end of a label such as `TP1`.
fn continues_before(before: &str, thousands: Option<char>) -> bool {
    let mut rev = before.chars().rev();
    let (next, then) = (rev.next(), rev.next());
    if next == Some(' ') && thousands == Some(' ') {
        let head = before[..before.len() - 1].trim_end_matches(char::is_numeric);
        return head.len() + 1 < before.len() && !head.ends_with(char::is_alphanumeric);
    }
    continues_number(next, then, None)
}

/// Checks that the levels point the way the side says and lie within
/// [`MAX_LEVEL_RATIO`] of each other. Distance, risk and market-price checks
/// belong to the broker, not here.
fn levels_consistent(intent: &Intent) -> bool {
    let (low, high) = match intent.entry {
        EntryPrice::Market => (None, None),
        EntryPrice::Limit(price) | EntryPrice::MarketAndLimit(price) => (Some(price), Some(price)),
        EntryPrice::Range { low, high } => {
            if low >= high {
                return false;
            }
            (Some(low), Some(high))
        }
    };
    let positive = intent.sl > Decimal::ZERO
        && intent.tps.iter().all(|tp| *tp > Decimal::ZERO)
        && low.is_none_or(|p| p > Decimal::ZERO);
    if !positive {
        return false;
    }
    let levels = || {
        [low, high]
            .into_iter()
            .flatten()
            .chain([intent.sl])
            .chain(intent.tps.iter().copied())
    };
    let (min, max) = (levels().min(), levels().max());
    if let (Some(min), Some(max)) = (min, max) {
        if max > min * Decimal::from(MAX_LEVEL_RATIO) {
            return false;
        }
    }
    let sl = intent.sl;
    match (intent.side, low, high) {
        (Side::Buy, Some(low), Some(high)) => sl < low && intent.tps.iter().all(|tp| *tp > high),
        (Side::Sell, Some(low), Some(high)) => sl > high && intent.tps.iter().all(|tp| *tp < low),
        (Side::Buy, _, _) => intent.tps.iter().all(|tp| *tp > sl),
        (Side::Sell, _, _) => intent.tps.iter().all(|tp| *tp < sl),
    }
}
