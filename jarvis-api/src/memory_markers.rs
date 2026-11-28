//! Jarvis's memory from a chat answer. While `JARVIS_MEMORY_ENABLED` is on,
//! an answer may end with up to [`MAX_SAVES`] lines `[[remember S: fact]]`
//! and [`MAX_UPDATES`] lines `[[update N S: fact]]`: S is the fact's
//! sensitivity, 1 (not sensitive) to 10 (very); missing or invalid is 10. N
//! is the number of a fact Core showed this turn, never a stored id. Core
//! saves automatically and adds a fixed note to the reply; the owner undoes
//! a save on the Memory page. The lines are model output: the caller only
//! honours them on a turn whose conversation never held untrusted text, and
//! [`crate::memory::check`] refuses markup, links and credentials. Notes
//! never repeat refused text.

use std::time::Duration;

use uuid::Uuid;

use crate::memory::{self, CreatedBy, Fact, MemoryError, STRICT_SENSITIVITY};
use crate::routes::memories::{audit_refusal, updated, written, DB_TIMEOUT};
use crate::AppState;

/// Saves honoured per answer.
pub(crate) const MAX_SAVES: usize = 2;
/// Updates honoured per answer.
pub(crate) const MAX_UPDATES: usize = 2;
/// Longest memory marker line taken as one: a fact of 300 characters of up
/// to 4 bytes each, and its prefix.
pub(crate) const MAX_LINE: usize = 1300;
/// Memory writes Jarvis may make for one owner per day.
// ponytail: an in-memory window, reset by a restart; count in the database
// if restarts ever let too many through.
const MAX_WRITES_PER_DAY: u32 = 20;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const REMEMBER: &str = "[[remember";
const UPDATE: &str = "[[update";

/// Added when the conversation holds text that is not the owner's.
pub(crate) const TAINTED_NOTE: &str = "Not saved to memory: this chat holds text from the \
web, a page, a job, a photo or earlier chats, so I never save from it. Tell me again in a \
new chat.";
/// Stored when a reply was nothing but memory markers Core does not honour.
pub(crate) const NOT_HERE_REPLY: &str = "I can't save to memory here.";
const UNREADABLE_NOTE: &str = "Not saved to memory: I could not read that note.";
const DAY_LIMIT_NOTE: &str = "Not saved to memory: too many memory changes today.";
const NOT_SHOWN_NOTE: &str = "Memory not updated: I can only change a note I was shown.";
const PAGE_NOTE: &str = "You can change or remove it on the Memory page.";

/// A `[[remember S: fact]]` line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Remember {
    pub score: Option<i64>,
    pub text: String,
}

/// A `[[update N S: fact]]` line: `handle` is N, from 1.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Update {
    pub handle: usize,
    pub score: Option<i64>,
    pub text: String,
}

/// Whether a trailing line is a memory marker, valid or not.
pub(crate) fn is_marker(line: &str) -> bool {
    line.starts_with(REMEMBER) || line.starts_with(UPDATE)
}

/// The words before the first `:` and the text after it, of a line of at
/// most [`MAX_LINE`] bytes that is `prefix`, a space or `:`, and `]]` last.
fn split<'a>(line: &'a str, prefix: &str) -> Option<(Vec<&'a str>, &'a str)> {
    let body = line.strip_prefix(prefix)?.strip_suffix("]]")?;
    if line.len() > MAX_LINE || !body.starts_with([' ', ':']) {
        return None;
    }
    let (head, text) = body.split_once(':')?;
    Some((head.split_whitespace().collect(), text.trim()))
}

/// A score word: 1 or 2 digits, else `None` (stored as 10).
fn score(word: &str) -> Option<i64> {
    (word.len() <= 2 && word.bytes().all(|b| b.is_ascii_digit()))
        .then(|| word.parse().ok())
        .flatten()
}

/// `[[remember: fact]]` or `[[remember S: fact]]`.
pub(crate) fn remember(line: &str) -> Option<Remember> {
    let (head, text) = split(line, REMEMBER)?;
    let score = match head.as_slice() {
        [] => None,
        [word] => score(word),
        _ => return None,
    };
    Some(Remember {
        score,
        text: text.to_owned(),
    })
}

/// `[[update N: fact]]` or `[[update N S: fact]]`, N from 1 to 99.
pub(crate) fn update(line: &str) -> Option<Update> {
    let (head, text) = split(line, UPDATE)?;
    let (handle, score) = match head.as_slice() {
        [handle] => (handle, None),
        [handle, word] => (handle, self::score(word)),
        _ => return None,
    };
    let handle = self::score(handle).filter(|n| *n >= 1)? as usize;
    Some(Update {
        handle,
        score,
        text: text.to_owned(),
    })
}

/// Phrases with which the owner asks to make a fact less sensitive.
const LOWER: [&str; 20] = [
    "less sensitive",
    "less private",
    "not sensitive",
    "not private",
    "isn't sensitive",
    "isn't private",
    "no longer sensitive",
    "no longer private",
    "lower the sensitivity",
    "lower its sensitivity",
    "lower sensitivity",
    "minder gevoelig",
    "minder privé",
    "minder prive",
    "niet gevoelig",
    "niet privé",
    "niet prive",
    "niet meer gevoelig",
    "niet meer privé",
    "gevoeligheid verlagen",
];
/// Words that may turn such a phrase around or ask for the opposite: then
/// nothing is lowered.
const NOT_LOWER: [&str; 15] = [
    "don't",
    "dont",
    "do not",
    "shouldn't",
    "should not",
    "never",
    "nooit",
    "not less",
    "not lower",
    "niet minder",
    "niet lager",
    "niet verlagen",
    "enough",
    "genoeg",
    "more",
];

/// Whether the owner's own message of this turn asks to lower a score: one
/// of [`LOWER`] and none of [`NOT_LOWER`], as whole words, ignoring case,
/// spacing and punctuation. When unsure, it says no; then a score is only
/// ever raised.
pub(crate) fn owner_asked_lower(message: &str) -> bool {
    let words: Vec<String> = message
        .to_lowercase()
        .replace('’', "'")
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect();
    let text = format!(" {} ", words.join(" "));
    let has = |phrase: &&str| text.contains(&format!(" {phrase} "));
    LOWER.iter().any(has) && !NOT_LOWER.iter().any(has)
}

/// The score an update stores: as given only when it raises the stored one
/// or the owner asked to lower it, else the stored score.
pub(crate) fn updated_score(stored: u8, raw: Option<i64>, may_lower: bool) -> u8 {
    let asked = memory::sensitivity(raw);
    if asked >= stored || may_lower {
        asked
    } else {
        stored
    }
}

/// `head` and the fact's text, or `strict` alone for a fact that stays on
/// the Home Node: the reply goes to the chat's model in later turns.
fn changed_note(fact: &Fact, head: &str, strict: &str) -> String {
    if fact.sensitivity >= STRICT_SENSITIVITY {
        strict.to_owned()
    } else {
        format!("{head}: \"{}\".", fact.text)
    }
}

fn refused_note(head: &str, refused: &MemoryError) -> String {
    let reason = match refused {
        MemoryError::Invalid(_) => "a note is one short line without links or markup.",
        MemoryError::Credential => "I never keep passwords, codes, keys or seed phrases.",
        MemoryError::Full => "memory is full. Remove notes on the Memory page first.",
        MemoryError::Duplicate => "another note already says that.",
        MemoryError::Conflict => "that note changed meanwhile.",
        MemoryError::NotFound => "that note is gone.",
        MemoryError::Database | MemoryError::InvalidData => "memory is unavailable right now.",
    };
    tracing::info!(reason, "memory marker not honoured");
    format!("{head}: {reason}")
}

/// The note on a save: built only from the score and text the line asked
/// for, never from what is stored, so a guessed line learns nothing about
/// a strict fact. A bump reads like a new save.
fn saved_note(save: &Remember) -> String {
    if memory::sensitivity(save.score) >= STRICT_SENSITIVITY {
        format!("Saved a private note to memory. {PAGE_NOTE}")
    } else {
        format!("Saved to memory: \"{}\". {PAGE_NOTE}", save.text)
    }
}

/// The audit event, fact and revision of a save: a bump is an update.
fn saved(result: &(Fact, bool)) -> Option<(&'static str, String, u64)> {
    let (fact, bumped) = result;
    let event = if *bumped {
        "memory.updated"
    } else {
        "memory.created"
    };
    Some((event, fact.id.clone(), fact.revision))
}

/// Carries out the memory lines of an answer for `user` in `conversation`
/// and returns one note per line for the reply. `shown` are the facts Core
/// showed this turn, numbered from 1; `owner_message` is the owner's own
/// message of this turn. Every committed write (also a save that only
/// bumped a fact, audited as an update) publishes `memory.changed` and
/// writes an audit row with the fact id only; a refused one writes a
/// `memory.refused` row with its kind only.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply(
    state: &AppState,
    user: Uuid,
    device: Uuid,
    conversation: Uuid,
    owner_message: &str,
    shown: &[Fact],
    saves: &[Remember],
    updates: &[Update],
) -> Vec<String> {
    let mut notes = Vec::new();
    if saves.len() > MAX_SAVES || updates.len() > MAX_UPDATES {
        tracing::info!(
            saves = saves.len(),
            updates = updates.len(),
            "memory markers over the limit dropped"
        );
        notes.push(format!(
            "At most {MAX_SAVES} saves and {MAX_UPDATES} updates per reply are done."
        ));
    }
    if saves.is_empty() && updates.is_empty() {
        // Only malformed lines were taken off.
        audit_refusal(state, device, "unreadable").await;
        notes.push(UNREADABLE_NOTE.to_owned());
    }
    let owner = user.hyphenated().to_string();
    let day_key = format!("memory:user:{user}");
    let within_day = || {
        state
            .rate_limiter
            .check_reserved(&day_key, MAX_WRITES_PER_DAY, DAY)
    };
    for save in saves.iter().take(MAX_SAVES) {
        if !within_day() {
            audit_refusal(state, device, "rate_limited").await;
            notes.push(DAY_LIMIT_NOTE.to_owned());
            return notes;
        }
        // A bump whose outcome is unknown names the fact it would bump.
        let id = Uuid::now_v7();
        let same =
            tokio::time::timeout(DB_TIMEOUT, memory::same_fact(&state.db, &owner, &save.text));
        let (event, named) = match same.await {
            Ok(Ok(Some(existing))) => ("memory.updated", existing),
            _ => ("memory.created", id.hyphenated().to_string()),
        };
        let (db, owner, text, score) = (
            state.db.clone(),
            owner.clone(),
            save.text.clone(),
            save.score,
        );
        let create = async move {
            memory::create(
                &db,
                &owner,
                id,
                &text,
                score,
                CreatedBy::Jarvis,
                Some(conversation),
            )
            .await
        };
        let result = written(state, device, user, event, named, create, saved).await;
        notes.push(match result {
            Ok(_) => saved_note(save),
            Err(refused) => refused_note("Not saved to memory", &refused),
        });
    }
    let may_lower = owner_asked_lower(owner_message);
    for change in updates.iter().take(MAX_UPDATES) {
        let Some(fact) = shown.get(change.handle - 1) else {
            tracing::info!("memory update of a fact not shown dropped");
            audit_refusal(state, device, "not_shown").await;
            notes.push(NOT_SHOWN_NOTE.to_owned());
            continue;
        };
        if !within_day() {
            audit_refusal(state, device, "rate_limited").await;
            notes.push(DAY_LIMIT_NOTE.to_owned());
            return notes;
        }
        let score = updated_score(fact.sensitivity, change.score, may_lower);
        let (db, owner, id, text) = (
            state.db.clone(),
            owner.clone(),
            fact.id.clone(),
            change.text.clone(),
        );
        let expected = fact.revision;
        let write = async move {
            memory::update(&db, &owner, &id, expected, &text, Some(i64::from(score))).await
        };
        let updated = written(
            state,
            device,
            user,
            "memory.updated",
            fact.id.clone(),
            write,
            updated,
        )
        .await;
        notes.push(match updated {
            Ok(fact) => format!(
                "{} {PAGE_NOTE}",
                changed_note(
                    &fact,
                    "Updated in memory",
                    "Updated a private note in memory."
                )
            ),
            Err(refused) => refused_note("Memory not updated", &refused),
        });
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remember_lines_parse_with_or_without_a_score() {
        let fact = |score, text: &str| {
            Some(Remember {
                score,
                text: text.into(),
            })
        };
        assert_eq!(
            remember("[[remember 3: Likes tea]]"),
            fact(Some(3), "Likes tea")
        );
        assert_eq!(remember("[[remember: Likes tea]]"), fact(None, "Likes tea"));
        assert_eq!(
            remember("[[remember  7 :  Has a dog: Rex ]]"),
            fact(Some(7), "Has a dog: Rex")
        );
        // An invalid score is kept as missing: the store makes it 10.
        for line in [
            "[[remember x: Likes tea]]",
            "[[remember 100: Likes tea]]",
            "[[remember -1: Likes tea]]",
        ] {
            assert_eq!(remember(line), fact(None, "Likes tea"), "{line}");
        }
        assert_eq!(memory::sensitivity(Some(0)), 10);
        assert_eq!(memory::sensitivity(Some(11)), 10);
        for malformed in [
            "[[remember Likes tea]]",
            "[[remembered 3: Likes tea]]",
            "[[remember 3 4: Likes tea]]",
            "[[remember 3: Likes tea",
            "[[remember 3: Likes tea]] ",
        ] {
            assert_eq!(remember(malformed), None, "{malformed}");
        }
        let long = format!("[[remember 3: {}]]", "é".repeat(MAX_LINE));
        assert_eq!(remember(&long), None);
        let longest = format!(
            "[[remember 10: {}]]",
            "\u{10348}".repeat(memory::MAX_TEXT_CHARS)
        );
        assert!(longest.len() <= MAX_LINE);
        assert!(remember(&longest).is_some());
    }

    #[test]
    fn update_lines_name_a_shown_number() {
        assert_eq!(
            update("[[update 2 4: Lives in Delft]]"),
            Some(Update {
                handle: 2,
                score: Some(4),
                text: "Lives in Delft".into()
            })
        );
        assert_eq!(update("[[update 1: Lives in Delft]]").unwrap().score, None);
        assert_eq!(
            update("[[update 1 x: Lives in Delft]]").unwrap().score,
            None
        );
        for malformed in [
            "[[update: Lives in Delft]]",
            "[[update 0: Lives in Delft]]",
            "[[update 100: Lives in Delft]]",
            "[[update 0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b: x]]",
            "[[update 1 2 3: Lives in Delft]]",
            "[[updates 1: Lives in Delft]]",
        ] {
            assert_eq!(update(malformed), None, "{malformed}");
        }
    }

    #[test]
    fn scores_are_only_lowered_when_the_owner_asks_in_that_turn() {
        for asked in [
            "Make that less sensitive",
            "my address is not   private anymore",
            "It isn’t private",
            "Dat is niet meer privé hoor",
            "zet het op minder gevoelig",
            "Lower the sensitivity of the tea note to 2",
            "Not private, please.",
        ] {
            assert!(owner_asked_lower(asked), "{asked}");
        }
        for not_asked in [
            "Remember I live in Delft",
            "Don't make it less sensitive",
            "it's not less private than before",
            "never lower the sensitivity",
            "niet verlagen, het is niet privé genoeg",
            "maak het niet minder gevoelig",
            "it shouldn't be less sensitive",
            "that is not private enough",
            "harmless sensitive data",
            "make it more private, not sensitive to others",
            "This is private",
            "",
        ] {
            assert!(!owner_asked_lower(not_asked), "{not_asked}");
        }
        // Raising always holds; lowering only when asked; missing is 10.
        assert_eq!(updated_score(4, Some(7), false), 7);
        assert_eq!(updated_score(7, Some(4), false), 7);
        assert_eq!(updated_score(7, Some(4), true), 4);
        assert_eq!(updated_score(3, None, false), 10);
        assert_eq!(updated_score(3, None, true), 10);
        assert_eq!(updated_score(9, Some(0), true), 10);
    }

    #[test]
    fn notes_never_repeat_refused_or_strict_text() {
        let fact = |sensitivity| Fact {
            id: Uuid::now_v7().to_string(),
            text: "Has diabetes".into(),
            sensitivity,
            created_by: CreatedBy::Jarvis,
            source_conversation_id: None,
            revision: 3,
            created_at: time::OffsetDateTime::now_utc(),
            updated_at: time::OffsetDateTime::now_utc(),
        };
        // A save's note comes from the line alone: a guess at a strict
        // stored fact reads exactly like a new save, never "already", and a
        // strict score never shows the text.
        let stored = fact(10);
        let guess = Remember {
            score: Some(1),
            text: "has diabetes".into(),
        };
        let note = saved_note(&guess);
        assert_eq!(
            note,
            format!("Saved to memory: \"has diabetes\". {PAGE_NOTE}")
        );
        assert!(!note.contains(&stored.text) && !note.contains("private"));
        assert!(!note.to_lowercase().contains("already"));
        for score in [None, Some(9), Some(10), Some(0)] {
            let strict = Remember {
                score,
                text: "Has diabetes".into(),
            };
            assert_eq!(
                saved_note(&strict),
                format!("Saved a private note to memory. {PAGE_NOTE}")
            );
        }
        assert_eq!(saved(&(stored.clone(), true)).unwrap().0, "memory.updated");
        assert_eq!(saved(&(stored, false)).unwrap().0, "memory.created");
        assert_eq!(
            changed_note(&fact(8), "Updated in memory", "Private."),
            "Updated in memory: \"Has diabetes\"."
        );
        assert_eq!(
            changed_note(&fact(STRICT_SENSITIVITY), "Updated in memory", "Private."),
            "Private."
        );
        let refused = refused_note("Not saved to memory", &MemoryError::Credential);
        assert_eq!(
            refused,
            "Not saved to memory: I never keep passwords, codes, keys or seed phrases."
        );
    }
}
