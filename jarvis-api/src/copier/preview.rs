//! What a config would have done with past messages: the parser's outcome per
//! message and the signal each follow-up would have been linked to.

use std::collections::HashMap;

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
            | SkipReason::InconsistentLevels => true,
        },
    }
}

/// `messages` and the result are newest first. A reply is linked to the
/// signal it answers, or to that of the follow-up it answers, and to nothing
/// else. Without a reply it is the author's last signal-like message, if that
/// is an entry.
pub(super) fn replay(
    template: &CompiledTemplate,
    messages: Vec<HistoryMessage>,
) -> Vec<PreviewRow> {
    // Message id to the entry it stands for.
    let mut entries: HashMap<String, String> = HashMap::new();
    // Author to the last signal-like message.
    let mut last: HashMap<String, String> = HashMap::new();
    let mut rows: Vec<PreviewRow> = messages
        .into_iter()
        .rev()
        .map(|mut message| {
            let parsed = Message {
                id: message.message_id.clone(),
                author_id: message.author_id.clone(),
                text: std::mem::take(&mut message.content),
                reply_to: message.reply_to.clone(),
                has_attachments: message.has_attachments,
            };
            let mut outcome = template.parse(&parsed);
            message.content = parsed.text;
            if message.truncated && outcome != Outcome::Skipped(SkipReason::AuthorNotAllowed) {
                outcome = Outcome::Skipped(SkipReason::TooLong);
            }
            let target = match &outcome {
                Outcome::Followup { reply_to, .. } => reply_to
                    .as_ref()
                    .or_else(|| last.get(&message.author_id))
                    .and_then(|id| entries.get(id))
                    .cloned(),
                Outcome::Entry(_) | Outcome::Skipped(_) => None,
            };
            let entry = match &outcome {
                Outcome::Entry(_) => Some(message.message_id.clone()),
                _ => target.clone(),
            };
            if let Some(entry) = entry {
                entries.insert(message.message_id.clone(), entry);
            }
            if is_signal_like(&outcome) {
                last.insert(message.author_id.clone(), message.message_id.clone());
            }
            PreviewRow {
                message,
                outcome,
                target_message_id: target,
            }
        })
        .collect();
    rows.reverse();
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copier::config::{tests::document, Config};
    use serde_json::{json, Value};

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
            .map(|(id, author, text, reply, _)| {
                HistoryMessage::fixture(id, author, text, *reply, false)
            })
            .collect();
        let rows = replay(config.template(), messages);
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
        // A cut text is never parsed.
        let cut = HistoryMessage::fixture("1", "31", ENTRY, None, true);
        let rows = replay(config.template(), vec![cut]);
        assert_eq!(rows[0].outcome, Outcome::Skipped(SkipReason::TooLong));
    }
}
