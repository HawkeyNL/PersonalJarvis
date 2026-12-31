//! Deterministic per-channel trading-signal templates.
//!
//! A template is JSON that an owner reviewed and approved. It says which
//! authors to trust, which instruments exist under which names, and which
//! regular expressions recognise an entry signal or a follow-up. Parsing is
//! pure and deterministic: no model runs at parse time, and nothing here does
//! I/O, risk sizing or order handling. Prices are `Decimal`, never floats.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use regex::{Regex, RegexBuilder};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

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
    pub pattern: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowupAction {
    MoveSlToEntry,
    CloseAll,
    /// The pattern may capture `percent`.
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
    followups: Vec<(FollowupAction, Regex)>,
    separator: char,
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
        let limit = has_group(&entry, "entry");
        let low = has_group(&entry, "entry_low");
        let high = has_group(&entry, "entry_high");
        if low != high || (limit && low) {
            return Err(TemplateError::EntryGroups);
        }

        if self.followups.len() > MAX_FOLLOWUPS {
            return Err(TemplateError::TooMany("followups"));
        }
        let mut followups = Vec::with_capacity(self.followups.len());
        for followup in &self.followups {
            let regex = build_regex(&followup.pattern)?;
            match followup.action {
                FollowupAction::ClosePartial => check_groups(&regex, &["percent"])?,
                FollowupAction::UpdateSl => {
                    check_groups(&regex, &["sl"])?;
                    if !has_group(&regex, "sl") {
                        return Err(TemplateError::MissingGroup("sl"));
                    }
                }
                _ => check_groups(&regex, &[])?,
            }
            followups.push((followup.action, regex));
        }

        Ok(CompiledTemplate {
            authors: self.authors,
            aliases,
            sides,
            entry,
            followups,
            separator: match self.decimal_separator {
                DecimalSeparator::Dot => '.',
                DecimalSeparator::Comma => ',',
            },
        })
    }
}

/// Normalises a non-empty, bounded word list to lower-case lookup keys.
fn words(list: &[String], max: usize, what: &'static str) -> Result<Vec<String>, TemplateError> {
    if list.is_empty() {
        return Err(TemplateError::Invalid(what));
    }
    if list.len() > max {
        return Err(TemplateError::TooMany(what));
    }
    list.iter()
        .map(|word| {
            let key = normalize(word).to_lowercase();
            if key.is_empty() || key.chars().count() > MAX_WORD_CHARS {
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
    Ok(RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()?)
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

/// Normalises text before matching so that look-alike tricks cannot change
/// what a pattern sees:
/// - NFKC folds compatibility forms (full-width letters and digits, ligatures,
///   styled maths letters) to their plain forms. It does not map letters of
///   other scripts, so a Cyrillic look-alike instrument stays unknown.
/// - Zero-width, bidi-control and other invisible format or control
///   characters are dropped: they could split a word so a pattern misses it,
///   or make the displayed text differ from what is parsed.
/// - Markdown emphasis characters are dropped so `**BUY**` reads as `BUY`.
/// - Whitespace runs collapse to one space.
fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.nfkc() {
        if c.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if is_invisible(c) || matches!(c, '*' | '_' | '~' | '`' | '|') {
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(c);
    }
    out
}

fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'                 // soft hyphen
            | '\u{034F}'               // combining grapheme joiner
            | '\u{061C}'               // Arabic letter mark
            | '\u{180E}'               // Mongolian vowel separator
            | '\u{200B}'..='\u{200F}'  // zero-width space/joiners, LRM, RLM
            | '\u{202A}'..='\u{202E}'  // bidi embeddings and overrides
            | '\u{2060}'..='\u{206F}'  // word joiner, invisible operators, isolates
            | '\u{FE00}'..='\u{FE0F}'  // variation selectors
            | '\u{FEFF}' // zero-width no-break space
        )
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

        let mut entries = self.entry.captures_iter(&text).take(2);
        let entry = entries.next();
        let mut matches = usize::from(entry.is_some()) + entries.count();
        let mut followup = None;
        for (action, regex) in &self.followups {
            let mut found = regex.captures_iter(&text).take(2);
            if let Some(caps) = found.next() {
                matches += 1 + found.count();
                followup = Some((*action, caps));
            }
        }
        match matches {
            0 if message.has_attachments => return Err(SkipReason::ImageOnly),
            0 => return Err(SkipReason::NoMatch),
            1 => {}
            _ => return Err(SkipReason::Ambiguous),
        }

        if let Some(caps) = entry {
            return self.entry(&caps).map(Outcome::Entry);
        }
        let (action, caps) = followup.ok_or(SkipReason::NoMatch)?;
        let reply_to = message
            .reply_to
            .clone()
            .ok_or(SkipReason::FollowupWithoutReply)?;
        let value = match action {
            FollowupAction::ClosePartial => match caps.name("percent") {
                Some(m) => {
                    let percent = self.number(m.as_str())?;
                    if percent <= Decimal::ZERO || percent > Decimal::ONE_HUNDRED {
                        return Err(SkipReason::InvalidNumber);
                    }
                    Some(percent)
                }
                None => None,
            },
            FollowupAction::UpdateSl => {
                let sl = caps.name("sl").ok_or(SkipReason::NoMatch)?;
                let sl = self.number(sl.as_str())?;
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

    fn entry(&self, caps: &regex::Captures<'_>) -> Result<Intent, SkipReason> {
        let group = |name| caps.name(name).map(|m| m.as_str());
        let side_word = group("side").ok_or(SkipReason::NoMatch)?;
        let side = *self
            .sides
            .get(&side_word.to_lowercase())
            .ok_or(SkipReason::NoMatch)?;
        let name = group("instrument").ok_or(SkipReason::NoMatch)?;
        let instrument = self
            .aliases
            .get(&name.to_lowercase())
            .ok_or(SkipReason::UnknownInstrument)?
            .clone();
        let sl = self.number(group("sl").ok_or(SkipReason::NoMatch)?)?;
        let entry = match (group("entry"), group("entry_low"), group("entry_high")) {
            (Some(price), _, _) => EntryPrice::Limit(self.number(price)?),
            (None, Some(low), Some(high)) => EntryPrice::Range {
                low: self.number(low)?,
                high: self.number(high)?,
            },
            (None, None, None) => EntryPrice::Market,
            _ => return Err(SkipReason::InconsistentLevels),
        };
        let tps = TP_GROUPS
            .iter()
            .filter_map(|name| group(name))
            .map(|tp| self.number(tp))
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

    fn number(&self, text: &str) -> Result<Decimal, SkipReason> {
        parse_number(text, self.separator).ok_or(SkipReason::InvalidNumber)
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
