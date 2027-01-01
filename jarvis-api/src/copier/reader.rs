//! The one reader of the ingest stream. It keeps the ingest's channel list
//! equal to the active channels, records what each message was read as, and
//! queues its entry for the worker, if there is one.
//!
//! The cursor moves only after an event is recorded. On any failure the reader
//! reconnects from the saved cursor, so an event can come twice but is never
//! lost without a gap.

use std::collections::BTreeSet;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use jarvis_signal_template::{Outcome, SkipReason};
use jarvis_store::Database;
use time::OffsetDateTime;
use tokio::time::{sleep, timeout, Instant};
use uuid::Uuid;

use super::config::{ApprovalError, ApprovedConfig};
use super::ingest::{Event, EventKind, Followed, IngestError, Streamed, WireGap};
use super::store::{self, CopierStoreError, Cursor, Gap, Signal, Waiting};
use super::worker::{self, Entry};
use super::{link, Copier};

/// For the database work of one step.
const DB_TIMEOUT: Duration = Duration::from_secs(10);
/// For the ingest to apply a channel list. Until then a new channel may still
/// miss messages, so its gap ends this much later.
const APPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Between two tries to bring the channel list up to date.
const SYNC_RETRY: Duration = Duration::from_secs(30);
const MIN_WAIT: Duration = Duration::from_secs(1);
const MAX_WAIT: Duration = Duration::from_secs(60);
/// An event that failed this often is given up once the database works.
const MAX_FAILURES: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReadError {
    Ingest(IngestError),
    /// The kind of error, never a value.
    Database(String),
    Panicked,
}

impl From<IngestError> for ReadError {
    fn from(error: IngestError) -> Self {
        Self::Ingest(error)
    }
}

impl From<CopierStoreError> for ReadError {
    fn from(error: CopierStoreError) -> Self {
        Self::Database(error.to_string())
    }
}

struct Reader {
    db: Database,
    copier: Arc<Copier>,
    /// Channels being added whose list may be applied late: their gap has to
    /// be saved again.
    unconfirmed: BTreeSet<Followed>,
    /// The event that failed last, and how often.
    failed: (Uuid, u64, u32),
    /// Why the channel list is not applied, as last logged.
    unapplied: Option<ReadError>,
}

/// Start the reader; one per process and ingest.
pub fn start(db: Database, copier: Arc<Copier>) -> tokio::task::JoinHandle<()> {
    let reader = Reader {
        db,
        copier,
        unconfirmed: BTreeSet::new(),
        failed: (Uuid::nil(), 0, 0),
        unapplied: None,
    };
    tokio::spawn(reader.run())
}

pub(super) async fn bounded<T, E: Into<ReadError>>(
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, ReadError> {
    match timeout(DB_TIMEOUT, work).await {
        Ok(result) => result.map_err(Into::into),
        Err(_) => Err(ReadError::Database("timeout".into())),
    }
}

/// A panic is a failure like any other, so the reader goes on after it.
pub(super) async fn caught<T>(
    work: impl Future<Output = Result<T, ReadError>>,
) -> Result<T, ReadError> {
    let mut work = std::pin::pin!(work);
    std::future::poll_fn(|cx| {
        let poll = AssertUnwindSafe(|| work.as_mut().poll(cx));
        catch_unwind(poll).unwrap_or(Poll::Ready(Err(ReadError::Panicked)))
    })
    .await
}

/// Whether `error` differs from the one logged last, which it then is.
pub(super) fn is_news(logged: &mut Option<ReadError>, error: &ReadError) -> bool {
    let news = logged.as_ref() != Some(error);
    *logged = Some(error.clone());
    news
}

/// The channels the ingest has to follow.
pub(crate) async fn wanted(db: &Database) -> Result<BTreeSet<Followed>, CopierStoreError> {
    let channels = store::channels(db).await?.into_iter();
    Ok(channels
        .filter(|channel| channel.active_version.is_some())
        .map(|channel| Followed {
            guild_id: channel.guild_id,
            channel_id: channel.id,
        })
        .collect())
}

impl Reader {
    async fn run(mut self) {
        let mut wait = MIN_WAIT;
        let mut logged = None;
        loop {
            let started = Instant::now();
            let Err(error) = caught(self.follow()).await;
            self.copier.set_caught_up(false);
            if started.elapsed() > MAX_WAIT {
                wait = MIN_WAIT;
                logged = None;
            }
            // Once per kind of failure, not once per try.
            if is_news(&mut logged, &error) {
                tracing::warn!(?error, "the copier does not read signals; trying again");
            }
            sleep(wait).await;
            wait = (wait * 2).min(MAX_WAIT);
        }
    }

    /// Follow the stream until something fails.
    async fn follow(&mut self) -> Result<std::convert::Infallible, ReadError> {
        let copier = self.copier.clone();
        // A list that cannot be set does not stop the channels already in it.
        let mut stale = !self.try_sync().await;
        let mut retry_at = Instant::now() + SYNC_RETRY;

        let stored = bounded(store::cursor(&self.db)).await?;
        let position = stored.map(|cursor| (cursor.instance_id, cursor.seq));
        let mut stream = copier.ingest.subscribe(position).await?;
        let mut cursor = match stored {
            Some(cursor) if cursor.instance_id == stream.instance_id => cursor,
            _ => {
                let cursor = Cursor {
                    instance_id: stream.instance_id,
                    seq: 0,
                    last_gap_seq: 0,
                    last_gap_at: later(stored.as_ref()),
                };
                self.drop_waiting(Waiting::All, "gap").await?;
                bounded(store::save_cursor(&self.db, &cursor)).await?;
                cursor
            }
        };
        tracing::info!("the copier reads signals");
        loop {
            copier.set_caught_up(cursor.seq + 1 >= stream.next_seq);
            tokio::select! {
                line = stream.next() => match line? {
                    Streamed::Event(event) => self.event(&mut cursor, event).await?,
                    Streamed::Gap(gap) => self.gap(&mut cursor, &gap).await?,
                    // At least every 15 s, so a stale list is retried.
                    Streamed::Ping => {}
                },
                () = copier.changed.notified() => {
                    stale = true;
                    retry_at = Instant::now();
                }
            }
            if stale && Instant::now() >= retry_at {
                stale = !self.try_sync().await;
                retry_at = Instant::now() + SYNC_RETRY;
            }
        }
    }

    async fn try_sync(&mut self) -> bool {
        match self.sync_channels().await {
            Ok(()) => {
                if self.unapplied.take().is_some() {
                    tracing::info!("the copier's channel list is applied");
                }
                true
            }
            Err(error) => {
                if is_news(&mut self.unapplied, &error) {
                    tracing::warn!(?error, "the copier's channel list is not applied yet");
                }
                false
            }
        }
    }

    /// Make the ingest follow exactly the active channels. What was posted in
    /// a channel before it is followed is never fetched and no gap line says
    /// so. The gap is saved first and ends only when the call has, so a crash
    /// in between leaves no hole.
    async fn sync_channels(&mut self) -> Result<(), ReadError> {
        let wanted = bounded(wanted(&self.db)).await?;
        let status = self.copier.ingest.status(APPLY_TIMEOUT).await?;
        let current: BTreeSet<Followed> = status.channels.into_iter().collect();
        self.unconfirmed
            .extend(wanted.difference(&current).cloned());
        let deadline = Instant::now() + APPLY_TIMEOUT;
        let gap = Gap {
            instance_id: status.instance_id,
            seq: status.next_seq.saturating_sub(1),
            at: OffsetDateTime::now_utc() + APPLY_TIMEOUT,
        };
        for channel in &self.unconfirmed {
            bounded(store::save_gap(&self.db, &channel.channel_id, &gap)).await?;
        }
        if wanted != current {
            // The time the gaps took to save counts too.
            let left = deadline.saturating_duration_since(Instant::now());
            self.copier.ingest.set_channels(&wanted, left).await?;
        }
        self.unconfirmed.clear();
        Ok(())
    }

    async fn gap(&self, cursor: &mut Cursor, gap: &WireGap) -> Result<(), ReadError> {
        match gap.only_in() {
            Some(channel) => self.channel_gap(cursor, channel, gap.seq).await?,
            None => {
                self.drop_waiting(Waiting::All, "gap").await?;
                cursor.last_gap_seq = gap.seq;
                cursor.last_gap_at = later(Some(cursor));
            }
        }
        cursor.seq = gap.seq;
        bounded(store::save_cursor(&self.db, cursor)).await
    }

    async fn channel_gap(
        &self,
        cursor: &Cursor,
        channel_id: &str,
        seq: u64,
    ) -> Result<(), ReadError> {
        let waiting = Waiting::Channel(channel_id);
        self.drop_waiting(waiting, "gap").await?;
        let gap = Gap {
            instance_id: cursor.instance_id,
            seq,
            at: OffsetDateTime::now_utc(),
        };
        bounded(store::save_gap(&self.db, channel_id, &gap)).await
    }

    /// Give up entries that were not sent yet: a newer message may say so.
    async fn drop_waiting(&self, which: Waiting<'_>, reason: &str) -> Result<(), ReadError> {
        bounded(store::skip_waiting(&self.db, which, reason)).await
    }

    async fn event(&mut self, cursor: &mut Cursor, event: Event) -> Result<(), ReadError> {
        let seq = event.seq;
        let channel_id = event.message.channel_id.clone();
        let (instance_id, failed, times) = self.failed;
        let again = (instance_id, failed) == (cursor.instance_id, seq);
        let times = if again { times } else { 0 };
        if times < MAX_FAILURES {
            // Counted first, so a panic counts too.
            self.failed = (cursor.instance_id, seq, times + 1);
            bounded(self.record(cursor, event)).await?;
        } else {
            // Only when the database takes this is the event itself at fault.
            // Otherwise it gets its tries again.
            self.failed = (Uuid::nil(), 0, 0);
            self.channel_gap(cursor, &channel_id, seq).await?;
            tracing::error!(
                seq,
                "a copier message could not be stored; skipped with a gap"
            );
        }
        cursor.seq = seq;
        // ponytail: one write per message in the followed channels, also those
        // of other people. Save less often if a channel is ever that busy.
        bounded(store::save_cursor(&self.db, cursor)).await
    }

    /// Record what the message says, and queue its entry. A change of a
    /// message takes the place of what was queued for it.
    async fn record(&self, cursor: &Cursor, event: Event) -> Result<(), ReadError> {
        let message_id = event.message.message_id.clone();
        let (kind, backfilled) = (event.kind, event.backfilled);
        let entry = self.read(cursor, event).await?;
        match entry {
            // Fetched later, so an edit or a deletion before it may be missing.
            Some(entry) if !backfilled => Ok(worker::queue(&self.db, &self.copier, entry).await?),
            _ if kind == EventKind::Create && !backfilled => Ok(()),
            _ => {
                let reason = match kind {
                    EventKind::Delete => "deleted",
                    _ => "superseded",
                };
                let waiting = Waiting::Message(&message_id);
                self.drop_waiting(waiting, reason).await
            }
        }
    }

    /// Store the signal in a message, and return it when it is an entry. One
    /// that should have been read but was not leaves a gap in its channel.
    async fn read(&self, cursor: &Cursor, event: Event) -> Result<Option<Entry>, ReadError> {
        // A signal stays the last one after it is deleted: a follow-up then
        // finds a trade that is gone, not an older one.
        if event.kind == EventKind::Delete {
            return Ok(None);
        }
        let mut message = event.message;
        let channel_id = message.channel_id.clone();
        let unread = || async {
            let saved = self.channel_gap(cursor, &channel_id, event.seq);
            saved.await.map(|()| None)
        };
        // ponytail: verified and compiled again for every message, a few
        // milliseconds. A cache may only ever hold the compiled template,
        // never the check.
        let config = match ApprovedConfig::load(&self.db, &channel_id).await {
            Ok(Some(config)) => config,
            Err(ApprovalError::Store(error)) if error.is_unavailable() => return Err(error.into()),
            Err(ApprovalError::Unavailable) => {
                return Err(ReadError::Database("device key unavailable".into()))
            }
            Ok(None) | Err(_) => return unread().await,
        };
        if message.author_id.is_none() {
            // A partial edit. An allowed author's message is stored already,
            // or it is from before a gap.
            let known = store::signal(&self.db, &message.message_id).await?;
            let Some(known) = known else { return Ok(None) };
            message.author_id = Some(known.signal.author_id);
        }
        let Some(mut message) = message.checked() else {
            return unread().await;
        };
        let outcome = link::read(config.config().template(), &mut message);
        if outcome == Outcome::Skipped(SkipReason::AuthorNotAllowed) {
            return Ok(None);
        }
        let Some(posted_at) = from_ms(message.created_at_ms) else {
            return unread().await;
        };
        let mut target = None;
        let mut reason = None;
        if let Outcome::Followup { reply_to, .. } = &outcome {
            let author = &message.author_id;
            let candidate = link::stored_candidate(
                &self.db,
                &channel_id,
                author,
                posted_at,
                reply_to.as_deref(),
            );
            match link::target(candidate.await?) {
                Ok(entry) => target = Some(entry),
                Err(none) => reason = Some(none.code().to_owned()),
            }
        }
        let edited_at = message.edited_at_ms.and_then(from_ms);
        let entry = match &outcome {
            Outcome::Entry(intent) => Some(Entry {
                message_id: message.message_id.clone(),
                channel_id: channel_id.clone(),
                posted_at,
                edited_at,
                config_version: config.version(),
                intent: intent.clone(),
            }),
            _ => None,
        };
        let signal = Signal {
            id: message.message_id,
            channel_id,
            author_id: message.author_id,
            seq: event.seq,
            instance_id: cursor.instance_id,
            posted_at,
            edited_at,
            received_at: OffsetDateTime::now_utc(),
            backfilled: event.backfilled,
            signal_like: link::is_signal_like(&outcome),
            outcome,
            reason,
            target_message_id: target,
            config_version: config.version(),
        };
        store::record_signal(&self.db, &signal).await?;
        Ok(entry)
    }
}

/// Now, but never before the last gap: the clock can be set back.
fn later(cursor: Option<&Cursor>) -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    cursor.map_or(now, |cursor| cursor.last_gap_at.max(now))
}

fn from_ms(ms: i64) -> Option<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_is_a_failure_the_reader_goes_on_after() {
        let work = async {
            tokio::task::yield_now().await;
            assert_eq!(std::env::args().count(), 0, "a panic");
            Ok(())
        };
        assert_eq!(caught(work).await, Err(ReadError::Panicked));
        assert_eq!(caught(async { Ok(1) }).await, Ok(1));
    }

    #[test]
    fn an_error_names_its_kind_and_is_news_once() {
        let error = ReadError::from(CopierStoreError::Database("Query".into()));
        assert!(format!("{error:?}").contains("Query"));
        let mut logged = None;
        assert!(is_news(&mut logged, &error));
        assert!(!is_news(&mut logged, &error));
        assert!(is_news(&mut logged, &IngestError::Busy.into()));
        assert!(is_news(&mut logged, &error));
    }
}
