//! What a config would have done with past messages: the parser's outcome per
//! message and the signal each follow-up would have been linked to.

use std::collections::HashMap;
use std::time::Instant;

use jarvis_signal_template::{CompiledTemplate, Message, Outcome, SkipReason};
use serde::Serialize;

use super::ingest::HistoryMessage;

/// No `Debug`: it holds message text.
#[derive(Serialize)]
pub struct PreviewRow {
    #[serde(flatten)]
    message: HistoryMessage,
    outcome: Outcome,
    /// The entry a follow-up would have been applied to.
    target_message_id: Option<String>,
}

/// Whether a message looks like a signal, parsed or not. A follow-up without
/// a reply belongs to the author's last such message, so an unreadable signal
/// in between must not be passed over.
pub fn is_signal_like(outcome: &Outcome) -> bool {
    match outcome {
        Outcome::Entry(_) => true,
        Outcome::Followup { .. } => false,
        Outcome::Skipped(reason) => match reason {
            SkipReason::AuthorNotAllowed | SkipReason::NoMatch => false,
            SkipReason::TooLong
            | SkipReason::Ambiguous
            | SkipReason::UnknownInstrument
            | SkipReason::ImageOnly
            | SkipReason::InvalidNumber
            | SkipReason::InconsistentLevels
            | SkipReason::Forwarded => true,
        },
    }
}

/// What the parser makes of a message. An allowed author's forward or cut
/// text cannot be read whole, whatever the part that is there says.
fn read(template: &CompiledTemplate, message: &mut HistoryMessage) -> Outcome {
    let parsed = Message {
        id: message.message_id.clone(),
        author_id: message.author_id.clone(),
        text: std::mem::take(&mut message.content),
        reply_to: message.reply_to.clone(),
        has_attachments: message.has_attachments,
    };
    let outcome = template.parse(&parsed);
    message.content = parsed.text;
    match outcome {
        Outcome::Skipped(SkipReason::AuthorNotAllowed) => outcome,
        _ if message.forwarded => Outcome::Skipped(SkipReason::Forwarded),
        _ if message.truncated => Outcome::Skipped(SkipReason::TooLong),
        _ => outcome,
    }
}

/// `messages` and the result are newest first. The flag is false when the
/// deadline passed: the rows are then the newest part. A reply is linked to
/// the signal it answers, or to that of the follow-up it answers, and to
/// nothing else. Without a reply it is the author's last signal-like message,
/// if that is an entry.
pub(super) fn replay(
    template: &CompiledTemplate,
    messages: Vec<HistoryMessage>,
    deadline: Instant,
) -> (Vec<PreviewRow>, bool) {
    let total = messages.len();
    // Reading is the slow part, so the deadline is here.
    let mut rows: Vec<PreviewRow> = messages
        .into_iter()
        .take_while(|_| Instant::now() < deadline)
        .map(|mut message| PreviewRow {
            outcome: read(template, &mut message),
            message,
            target_message_id: None,
        })
        .collect();
    // Message id to the entry it stands for.
    let mut entries: HashMap<String, String> = HashMap::new();
    // Author to the last signal-like message.
    let mut last: HashMap<String, String> = HashMap::new();
    for row in rows.iter_mut().rev() {
        let id = &row.message.message_id;
        let author = &row.message.author_id;
        let entry = match &row.outcome {
            Outcome::Entry(_) => Some(id.clone()),
            Outcome::Followup { reply_to, .. } => {
                row.target_message_id = reply_to
                    .as_ref()
                    .or_else(|| last.get(author))
                    .and_then(|id| entries.get(id))
                    .cloned();
                row.target_message_id.clone()
            }
            Outcome::Skipped(_) => None,
        };
        if let Some(entry) = entry {
            entries.insert(id.clone(), entry);
        }
        if is_signal_like(&row.outcome) {
            last.insert(author.clone(), id.clone());
        }
    }
    let finished = rows.len() == total;
    (rows, finished)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copier::config::{tests::document, Config};
    use serde_json::{json, Value};

    fn later() -> Instant {
        Instant::now() + std::time::Duration::from_secs(60)
    }

    #[test]
    fn follow_ups_are_linked_like_live_ones() {
        const ENTRY: &str = "buy gold sl 2400 tp 2500";
        const MOVE: &str = "sl to entry";
        let config = Config::parse(&document().to_string()).unwrap();
        // Oldest first: id, author, text, reply, expected target.
        let cases = [
            ("1", "31", MOVE, None, None), // Nothing before it.
            ("2", "31", ENTRY, None, None),
            ("3", "31", "nice weather", None, None),
            ("4", "31", MOVE, None, Some("2")),
            ("5", "99", ENTRY, None, None), // Not an allowed author.
            ("6", "31", MOVE, None, Some("2")),
            ("7", "31", "buy gold sl 2600 tp 2500", None, None), // Unusable levels.
            ("8", "31", MOVE, None, None),                       // It may mean 7, so not 2.
            ("9", "31", MOVE, Some("2"), Some("2")),
            ("10", "31", MOVE, Some("4"), Some("2")), // Through a follow-up.
            ("11", "31", ENTRY, None, None),
            ("12", "31", MOVE, Some("3"), None), // A reply never falls back.
            ("13", "31", MOVE, Some("404"), None),
            ("14", "31", MOVE, None, Some("11")),
        ];
        let messages = cases
            .iter()
            .rev()
            .map(|(id, author, text, reply, _)| HistoryMessage::fixture(id, author, text, *reply))
            .collect();
        let (rows, finished) = replay(config.template(), messages, later());
        assert!(finished);
        let targets: Vec<_> = rows
            .iter()
            .rev()
            .map(|row| {
                (
                    row.message.message_id.as_str(),
                    row.target_message_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(targets, cases.map(|(id, _, _, _, target)| (id, target)));

        let row: Value = serde_json::to_value(&rows[12]).unwrap();
        assert_eq!(row["message_id"], "2");
        assert_eq!(row["content"], ENTRY);
        assert_eq!(row["outcome"]["entry"]["sl"], json!("2400"));
        assert_eq!(row["target_message_id"], Value::Null);
    }

    #[test]
    fn a_forward_or_cut_text_is_unreadable_and_blocks_older_entries() {
        const ENTRY: &str = "buy gold sl 2400 tp 2500";
        let config = Config::parse(&document().to_string()).unwrap();
        let replayed = |author: &str, text: &str, forwarded: bool, truncated: bool| {
            let mut unreadable = HistoryMessage::fixture("2", author, text, None);
            unreadable.forwarded = forwarded;
            unreadable.truncated = truncated;
            let messages = vec![
                HistoryMessage::fixture("3", "31", "sl to entry", None),
                unreadable,
                HistoryMessage::fixture("1", "31", ENTRY, None),
            ];
            let (mut rows, _) = replay(config.template(), messages, later());
            let target = rows[0].target_message_id.take();
            (rows.swap_remove(1).outcome, target)
        };
        let skipped = Outcome::Skipped;
        for text in ["", ENTRY, "sl to entry"] {
            assert_eq!(
                replayed("31", text, true, false),
                (skipped(SkipReason::Forwarded), None)
            );
            assert_eq!(
                replayed("31", text, false, true),
                (skipped(SkipReason::TooLong), None)
            );
        }
        // Someone else's says nothing about this author's signals.
        assert_eq!(
            replayed("99", "", true, false),
            (skipped(SkipReason::AuthorNotAllowed), Some("1".into()))
        );
    }

    #[test]
    fn a_replay_stops_at_its_deadline() {
        let config = Config::parse(&document().to_string()).unwrap();
        let messages = vec![HistoryMessage::fixture("1", "31", "text", None)];
        let (rows, finished) = replay(config.template(), messages, Instant::now());
        assert!(rows.is_empty() && !finished);
    }
}
