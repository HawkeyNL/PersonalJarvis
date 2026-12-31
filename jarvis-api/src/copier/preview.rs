//! What a config would have done with past messages: the parser's outcome per
//! message and the signal each follow-up would have been linked to.

use std::collections::HashMap;
use std::time::Instant;

use jarvis_signal_template::{CompiledTemplate, Outcome};
use serde::Serialize;

use super::ingest::HistoryMessage;
use super::link::{self, Candidate, Earlier};

/// No `Debug`: it holds message text.
#[derive(Serialize)]
pub struct PreviewRow {
    #[serde(flatten)]
    message: HistoryMessage,
    outcome: Outcome,
    /// The entry a follow-up would have been applied to.
    target_message_id: Option<String>,
}

/// `messages` and the result are newest first. The flag is false when the
/// deadline passed: the rows are then the newest part. Follow-ups are
/// linked by [`link::target`].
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
            outcome: link::read(template, &mut message),
            message,
            target_message_id: None,
        })
        .collect();
    let mut seen: HashMap<String, Earlier> = HashMap::new();
    // Author to the last signal-like message.
    let mut last: HashMap<String, Earlier> = HashMap::new();
    for row in rows.iter_mut().rev() {
        let id = &row.message.message_id;
        let author = &row.message.author_id;
        let earlier = match &row.outcome {
            Outcome::Entry(_) => Earlier::Entry(id.clone()),
            Outcome::Followup { reply_to, .. } => {
                let candidate = match reply_to {
                    Some(id) => Candidate::Reply(seen.get(id).cloned()),
                    None => Candidate::Previous(last.get(author).cloned()),
                };
                row.target_message_id = link::target(candidate).ok();
                match &row.target_message_id {
                    Some(entry) => Earlier::Followup(entry.clone()),
                    None => Earlier::Other,
                }
            }
            Outcome::Skipped(_) => Earlier::Other,
        };
        if link::is_signal_like(&row.outcome) {
            last.insert(author.clone(), earlier.clone());
        }
        seen.insert(id.clone(), earlier);
    }
    let finished = rows.len() == total;
    (rows, finished)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copier::config::{tests::document, Config};
    use crate::copier::link::tests::{CASES, ENTRY};
    use jarvis_signal_template::SkipReason;
    use serde_json::{json, Value};

    fn later() -> Instant {
        Instant::now() + std::time::Duration::from_secs(60)
    }

    #[test]
    fn follow_ups_are_linked_like_live_ones() {
        let config = Config::parse(&document().to_string()).unwrap();
        let messages = CASES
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
        assert_eq!(targets, CASES.map(|(id, _, _, _, target)| (id, target)));

        let row: Value = serde_json::to_value(&rows[12]).unwrap();
        assert_eq!(row["message_id"], "2");
        assert_eq!(row["content"], ENTRY);
        assert_eq!(row["outcome"]["entry"]["sl"], json!("2400"));
        assert_eq!(row["target_message_id"], Value::Null);
    }

    #[test]
    fn a_forward_or_cut_text_is_unreadable_and_blocks_older_entries() {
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
