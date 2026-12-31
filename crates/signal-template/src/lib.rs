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
//! - The entry pattern may match anywhere, but only once per message.
//! - A follow-up pattern must match the whole message: it is compiled as
//!   `^(?:pattern)$`.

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

const ENTRY_GROUPS: [&str; 11] = [
    "side",
    "instrument",
    "sl",
    "entry",
    "entry_low",
    "entry_high",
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
    pub entry_pattern: String,
    pub side_words: SideWords,
    #[serde(default)]
    pub followups: Vec<FollowupPattern>,
    pub decimal_separator: DecimalSeparator,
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
    pub action: FollowupAction,
    /// Must match the whole normalised message: compiled as `^(?:pattern)$`.
    pub pattern: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowupAction {
    MoveSlToEntry,
    CloseAll,
    /// The pattern must capture `percent`.
    ClosePartial,
    /// The pattern must capture `sl`.
    UpdateSl,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecimalSeparator {
    #[serde(rename = ".")]
    Dot,
    #[serde(rename = ",")]
    Comma,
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
    #[error("pattern matches the empty string")]
    MatchesEmpty,
    #[error("invalid pattern: {0}")]
    Regex(#[from] regex::Error),
    #[error("pattern is missing group {0:?}")]
    MissingGroup(&'static str),
    #[error("pattern has unknown group {0:?}")]
    UnknownGroup(String),
    #[error("entry groups must be `entry`, both `entry_low` and `entry_high`, or none")]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryPrice {
    Market,
    Limit(Decimal),
    Range { low: Decimal, high: Decimal },
}

/// A parsed entry signal. Not an order: sizing and risk checks happen later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
    /// The entry pattern matched more than once, or more than one of the
    /// entry and follow-up patterns matched.
    Ambiguous,
    UnknownInstrument,
    /// No pattern matched and the message carries attachments.
    ImageOnly,
    InvalidNumber,
    InconsistentLevels,
    FollowupWithoutReply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Entry(Intent),
    /// Applies to the signal `reply_to` points at; linking is the caller's job.
    Followup {
        action: FollowupAction,
        reply_to: String,
        value: Option<Decimal>,
    },
    Skipped(SkipReason),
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
    entry: Regex,
    entry_kind: EntryKind,
    followups: Vec<(FollowupAction, Regex)>,
    separator: char,
}

/// Which entry groups the template has; every match must fill them.
#[derive(Debug, Clone, Copy)]
enum EntryKind {
    Market,
    Limit,
    Range,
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

        let entry = build_regex(&self.entry_pattern)?;
        check_groups(&entry, &ENTRY_GROUPS)?;
        for required in ["side", "instrument", "sl"] {
            if !has_group(&entry, required) {
                return Err(TemplateError::MissingGroup(required));
            }
        }
        let entry_kind = match (
            has_group(&entry, "entry"),
            has_group(&entry, "entry_low"),
            has_group(&entry, "entry_high"),
        ) {
            (false, false, false) => EntryKind::Market,
            (true, false, false) => EntryKind::Limit,
            (false, true, true) => EntryKind::Range,
            _ => return Err(TemplateError::EntryGroups),
        };

        if self.followups.len() > MAX_FOLLOWUPS {
            return Err(TemplateError::TooMany("followups"));
        }
        let mut followups = Vec::with_capacity(self.followups.len());
        for followup in &self.followups {
            // Compiling the pattern on its own first proves its groups are
            // balanced, so it cannot break out of the anchoring wrapper.
            let regex = build_regex(&followup.pattern)?;
            let required = match followup.action {
                FollowupAction::ClosePartial => Some("percent"),
                FollowupAction::UpdateSl => Some("sl"),
                _ => None,
            };
            check_groups(&regex, required.as_slice())?;
            if let Some(group) = required {
                if !has_group(&regex, group) {
                    return Err(TemplateError::MissingGroup(group));
                }
            }
            let anchored = build_regex(&format!("^(?:{})$", followup.pattern))?;
            followups.push((followup.action, anchored));
        }

        Ok(CompiledTemplate {
            authors: self.authors,
            aliases,
            sides,
            entry,
            entry_kind,
            followups,
            separator: match self.decimal_separator {
                DecimalSeparator::Dot => '.',
                DecimalSeparator::Comma => ',',
            },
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
    if regex.is_match("") {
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

/// Parses a price or percentage strictly: ASCII digits with at most one
/// decimal separator and no thousands separators, so `1,234.5` is rejected
/// instead of guessed.
fn parse_number(text: &str, separator: char) -> Option<Decimal> {
    let (int, frac) = match text.split_once(separator) {
        Some((int, frac)) => (int, frac),
        None => (text, ""),
    };
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if int.is_empty()
        || !digits(int)
        || !digits(frac)
        || (frac.is_empty() && text.len() != int.len())
        || int.len() + frac.len() > MAX_DIGITS
        || frac.len() > MAX_FRACTION_DIGITS
    {
        return None;
    }
    if frac.is_empty() {
        Decimal::from_str(int).ok()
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
        let mut entries = self.entry.captures_iter(&text).filter(non_empty);
        let entry = entries.next();
        if entries.next().is_some() {
            return Err(SkipReason::Ambiguous);
        }
        let mut followups = self.followups.iter().filter_map(|(action, regex)| {
            regex
                .captures(&text)
                .filter(non_empty)
                .map(|caps| (*action, caps))
        });
        let followup = followups.next();
        if followups.next().is_some() {
            return Err(SkipReason::Ambiguous);
        }

        match (entry, followup) {
            (Some(_), Some(_)) => Err(SkipReason::Ambiguous),
            (Some(caps), None) => self.entry(&text, &caps).map(Outcome::Entry),
            (None, Some((action, caps))) => self.followup(message, &text, action, &caps),
            (None, None) if message.has_attachments => Err(SkipReason::ImageOnly),
            (None, None) => Err(SkipReason::NoMatch),
        }
    }

    fn followup(
        &self,
        message: &Message,
        text: &str,
        action: FollowupAction,
        caps: &Captures<'_>,
    ) -> Result<Outcome, SkipReason> {
        let reply_to = message
            .reply_to
            .clone()
            .ok_or(SkipReason::FollowupWithoutReply)?;
        let value = match action {
            FollowupAction::ClosePartial => {
                let percent = caps.name("percent").ok_or(SkipReason::NoMatch)?;
                let percent = self.number(text, percent)?;
                if percent <= Decimal::ZERO || percent > Decimal::ONE_HUNDRED {
                    return Err(SkipReason::InvalidNumber);
                }
                Some(percent)
            }
            FollowupAction::UpdateSl => {
                let sl = caps.name("sl").ok_or(SkipReason::NoMatch)?;
                let sl = self.number(text, sl)?;
                if sl <= Decimal::ZERO {
                    return Err(SkipReason::InconsistentLevels);
                }
                Some(sl)
            }
            _ => None,
        };
        Ok(Outcome::Followup {
            action,
            reply_to,
            value,
        })
    }

    fn entry(&self, text: &str, caps: &Captures<'_>) -> Result<Intent, SkipReason> {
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
        // Every entry group the template has must be filled: a missing price
        // never turns into a market order.
        let entry = match self.entry_kind {
            EntryKind::Market => EntryPrice::Market,
            EntryKind::Limit => EntryPrice::Limit(self.number(text, group("entry")?)?),
            EntryKind::Range => EntryPrice::Range {
                low: self.number(text, group("entry_low")?)?,
                high: self.number(text, group("entry_high")?)?,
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

    /// Parses a captured number, refusing a capture that is only part of a
    /// longer number (`1` out of `1,990`, `19` out of `19\u{301}90`).
    fn number(&self, text: &str, found: Match<'_>) -> Result<Decimal, SkipReason> {
        let mut before = text[..found.start()].chars().rev();
        let mut after = text[found.end()..].chars();
        let next = after.next();
        // A letter right after the capture (`19O0`, `199l`) may be a
        // look-alike digit; a label before it (`SL1990`) is fine.
        if continues_number(before.next(), before.next())
            || continues_number(next, after.next())
            || next.is_some_and(char::is_alphanumeric)
        {
            return Err(SkipReason::InvalidNumber);
        }
        parse_number(found.as_str(), self.separator).ok_or(SkipReason::InvalidNumber)
    }
}

/// Whether `next`, the character beside a captured number, followed by
/// `then`, shows the number goes on: a digit, a combining mark, or a
/// separator (`.`, `,`, `'`, `\u{2019}`) with a digit behind it.
fn continues_number(next: Option<char>, then: Option<char>) -> bool {
    match next {
        Some('.' | ',' | '\'' | '\u{2019}') => then.is_some_and(char::is_numeric),
        Some(c) => c.is_numeric() || MARK.is_match(c.encode_utf8(&mut [0; 4])),
        None => false,
    }
}

/// Checks that the levels point the way the side says. Distance, risk and
/// market-price checks belong to the broker, not here.
fn levels_consistent(intent: &Intent) -> bool {
    let (low, high) = match intent.entry {
        EntryPrice::Market => (None, None),
        EntryPrice::Limit(price) => (Some(price), Some(price)),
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
    let sl = intent.sl;
    match (intent.side, low, high) {
        (Side::Buy, Some(low), Some(high)) => sl < low && intent.tps.iter().all(|tp| *tp > high),
        (Side::Sell, Some(low), Some(high)) => sl > high && intent.tps.iter().all(|tp| *tp < low),
        (Side::Buy, _, _) => intent.tps.iter().all(|tp| *tp > sl),
        (Side::Sell, _, _) => intent.tps.iter().all(|tp| *tp < sl),
    }
}
