//! How one message is read, and which entry a follow-up belongs to. The
//! preview and the live copier share both, so what the owner saw in the
//! preview is what happens.

use jarvis_signal_template::{CompiledTemplate, Message, Outcome, SkipReason};
use jarvis_store::Database;
use time::OffsetDateTime;

use super::ingest::HistoryMessage;
use super::store::{self, CopierStoreError, PreviousSignal, SignalKind, StoredSignal};

/// What the parser makes of a message. An allowed author's forward or cut
/// text cannot be read whole, whatever the part that is there says.
pub(super) fn read(template: &CompiledTemplate, message: &mut HistoryMessage) -> Outcome {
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

/// An earlier message, as far as a follow-up is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Earlier {
    /// An entry, with its message id.
    Entry(String),
    /// A follow-up, with the entry it was linked to.
    Followup(String),
    Other,
}

/// The one message a follow-up can belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Candidate {
    /// It is a reply. `None`: to a message that is not known here.
    Reply(Option<Earlier>),
    /// It is no reply. The author's last signal-like message before it.
    Previous(Option<Earlier>),
    /// It is no reply, and a signal may be missing before it.
    Gap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoTarget {
    ReplyNotASignal,
    NoEarlierSignal,
    /// The last signal-like message could not be read as an entry.
    PreviousUnreadable,
    Gap,
}

impl NoTarget {
    /// The fixed code stored with the follow-up.
    pub fn code(self) -> &'static str {
        match self {
            Self::ReplyNotASignal => "reply_not_a_signal",
            Self::NoEarlierSignal => "no_earlier_signal",
            Self::PreviousUnreadable => "previous_unreadable",
            Self::Gap => "gap",
        }
    }
}

/// The linking rule: the message id of the entry a follow-up is for. A reply
/// is for the entry it answers, or for that of the follow-up it answers. It
/// never falls back to another message, and nothing is guessed.
pub fn target(candidate: Candidate) -> Result<String, NoTarget> {
    match candidate {
        Candidate::Reply(Some(Earlier::Entry(id) | Earlier::Followup(id)))
        | Candidate::Previous(Some(Earlier::Entry(id))) => Ok(id),
        Candidate::Reply(_) => Err(NoTarget::ReplyNotASignal),
        Candidate::Previous(Some(_)) => Err(NoTarget::PreviousUnreadable),
        Candidate::Previous(None) => Err(NoTarget::NoEarlierSignal),
        Candidate::Gap => Err(NoTarget::Gap),
    }
}

impl From<StoredSignal> for Earlier {
    fn from(stored: StoredSignal) -> Self {
        match (stored.kind, stored.signal.target_message_id) {
            (SignalKind::Entry, _) => Self::Entry(stored.signal.id),
            (_, Some(entry)) => Self::Followup(entry),
            (_, None) => Self::Other,
        }
    }
}

/// The candidate of a live follow-up, from the stored signals.
pub async fn stored_candidate(
    db: &Database,
    channel_id: &str,
    author_id: &str,
    posted_at: OffsetDateTime,
    reply_to: Option<&str>,
) -> Result<Candidate, CopierStoreError> {
    if let Some(id) = reply_to {
        let answered = store::signal(db, id).await?;
        return Ok(Candidate::Reply(
            answered
                .filter(|stored| stored.signal.channel_id == channel_id)
                .map(Into::into),
        ));
    }
    let previous = store::previous_signal_like(db, channel_id, author_id, posted_at).await?;
    Ok(match previous {
        PreviousSignal::Found(stored) => Candidate::Previous(Some((*stored).into())),
        PreviousSignal::None => Candidate::Previous(None),
        PreviousSignal::Gap => Candidate::Gap,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::copier) const ENTRY: &str = "buy gold sl 2400 tp 2500";
    const MOVE: &str = "sl to entry";
    type Case = (
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
        Option<&'static str>,
    );
    /// Oldest first: id, author, text, reply, expected target. The preview
    /// and the stored signals are both held to these.
    pub(in crate::copier) const CASES: [Case; 14] = [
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

    #[test]
    fn only_a_reply_goes_through_a_follow_up() {
        use Candidate::*;
        let entry = || Some(Earlier::Entry("1".into()));
        let followup = || Some(Earlier::Followup("1".into()));
        for (candidate, expected) in [
            (Reply(entry()), Ok("1".to_string())),
            (Reply(followup()), Ok("1".into())),
            (Reply(Some(Earlier::Other)), Err(NoTarget::ReplyNotASignal)),
            (Reply(None), Err(NoTarget::ReplyNotASignal)),
            (Previous(entry()), Ok("1".into())),
            // A follow-up edited into something that looks like a signal.
            (Previous(followup()), Err(NoTarget::PreviousUnreadable)),
            (
                Previous(Some(Earlier::Other)),
                Err(NoTarget::PreviousUnreadable),
            ),
            (Previous(None), Err(NoTarget::NoEarlierSignal)),
            (Gap, Err(NoTarget::Gap)),
        ] {
            assert_eq!(target(candidate.clone()), expected, "{candidate:?}");
        }
    }
}
