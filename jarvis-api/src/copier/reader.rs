//! The one reader of the ingest stream. It keeps the ingest's channel list
//! equal to the channels that are active or have an open trade, records what
//! each message was read as, and queues its entry for the worker, if there is
//! one. A follow-up gets a row that says what has to be sent, or why not.
//!
//! The cursor moves only after an event is recorded. On any failure the reader
//! reconnects from the saved cursor, so an event can come twice but is never
//! lost without a gap.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use jarvis_copier_protocol::Link;
use jarvis_signal_template::{Action, Intent, Outcome, SkipReason};
use jarvis_store::Database;
use time::OffsetDateTime;
use tokio::time::{sleep, timeout, Instant};
use uuid::Uuid;

use super::config::{ApprovalError, ApprovedConfig, ExitConfig};
use super::ingest::{Event, EventKind, Followed, IngestError, Streamed, WireGap};
use super::link::Candidate;
use super::store::{
    self, CopierStoreError, Cursor, Dispatch, Environment, Gap, NewFollowup, Signal, SignalKind,
    Waiting, OUTCOME_UNKNOWN,
};
use super::worker::{self, Entry};
use super::{link, Copier};

/// For the database work of one step.
const DB_TIMEOUT: Duration = Duration::from_secs(10);
/// For the ingest to apply a channel list. Until then a new channel may still
/// miss messages, so its gap ends this much later.
const APPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Between two checks of the channel list. It also changes without the owner,
/// when the last trade of a stopped channel ends.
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
    /// Edits that could not be read, by message, with their time: an older text
    /// of such a message is not the last word.
    // ponytail: in memory, so an old text that comes only after a restart of
    // Core still counts.
    unread_edits: BTreeMap<String, i64>,
    /// Whether a gap from just before the start was looked for.
    looked_back: bool,
}

const MAX_UNREAD_EDITS: usize = 1000;

/// Start the reader; one per process and ingest.
pub fn start(db: Database, copier: Arc<Copier>) -> tokio::task::JoinHandle<()> {
    let reader = Reader {
        db,
        copier,
        unconfirmed: BTreeSet::new(),
        failed: (Uuid::nil(), 0, 0),
        unapplied: None,
        unread_edits: BTreeMap::new(),
        looked_back: false,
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

/// The channels the ingest has to follow: the active ones, and stopped ones
/// with an entry that left and may have an open trade.
pub(crate) async fn wanted(db: &Database) -> Result<BTreeSet<Followed>, CopierStoreError> {
    let channels = store::channels(db).await?.into_iter();
    let mut open = store::open_dispatches(db, None).await?;
    open.retain(|row| row.result != store::PENDING);
    Ok(channels
        .filter(|channel| {
            channel.active_version.is_some() || open.iter().any(|r| r.channel_id == channel.id)
        })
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
        if !self.looked_back {
            // Core may have stopped before the owner heard of it. At worst the
            // owner hears it twice, or of an approval.
            let gap = bounded(store::last_gap_at(&self.db)).await?;
            if gap.is_some_and(|at| OffsetDateTime::now_utc() - at < worker::MAX_AGE) {
                copier.messages_missed();
            }
            self.looked_back = true;
        }
        // A list that cannot be set does not stop the channels already in it.
        self.try_sync().await;
        let mut sync_at = Instant::now() + SYNC_RETRY;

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
                copier.messages_missed();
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
                    // At least every 15 s, so the list is checked in time.
                    Streamed::Ping => {}
                },
                () = copier.changed.notified() => sync_at = Instant::now(),
            }
            if Instant::now() >= sync_at {
                self.try_sync().await;
                sync_at = Instant::now() + SYNC_RETRY;
            }
        }
    }

    async fn try_sync(&mut self) {
        match self.sync_channels().await {
            Ok(()) => {
                if self.unapplied.take().is_some() {
                    tracing::info!("the copier's channel list is applied");
                }
            }
            Err(error) => {
                if is_news(&mut self.unapplied, &error) {
                    tracing::warn!(?error, "the copier's channel list is not applied yet");
                }
            }
        }
    }

    /// Make the ingest follow exactly the [`wanted`] channels. What was posted in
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
        self.copier.messages_missed();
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
        let (message_id, edited_at) =
            (event.message.message_id.clone(), event.message.edited_at_ms);
        let newer = self.unread_edits.get(&message_id).copied();
        if event.kind != EventKind::Delete && newer.is_some() && edited_at < newer {
            tracing::warn!(seq, "the text before an unreadable edit is not used");
            self.copier.messages_missed();
            cursor.seq = seq;
            return bounded(store::save_cursor(&self.db, cursor)).await;
        }
        let mut is_read = false;
        let (instance_id, failed, times) = self.failed;
        let again = (instance_id, failed) == (cursor.instance_id, seq);
        let times = if again { times } else { 0 };
        if times < MAX_FAILURES {
            // Counted first, so a panic counts too.
            self.failed = (cursor.instance_id, seq, times + 1);
            is_read = bounded(self.record(cursor, event)).await?;
        } else {
            // Only when the database takes this is the event itself at fault.
            // Otherwise it gets its tries again.
            self.failed = (Uuid::nil(), 0, 0);
            self.channel_gap(cursor, &channel_id, seq).await?;
            self.copier.messages_missed();
            tracing::error!(
                seq,
                "a copier message could not be stored; skipped with a gap"
            );
        }
        if let (false, Some(at)) = (is_read, edited_at) {
            self.unread_edits.insert(message_id, at);
            if self.unread_edits.len() > MAX_UNREAD_EDITS {
                // The lowest id, which is about the oldest message.
                self.unread_edits.pop_first();
            }
        }
        cursor.seq = seq;
        // ponytail: one write per message in the followed channels, also those
        // of other people. Save less often if a channel is ever that busy.
        bounded(store::save_cursor(&self.db, cursor)).await
    }

    /// Record what the message says, queue its entry and keep its follow-up. A
    /// change of a message takes the place of what did not leave of it. Returns
    /// whether it could be read.
    async fn record(&self, cursor: &Cursor, event: Event) -> Result<bool, ReadError> {
        let message_id = event.message.message_id.clone();
        let (kind, backfilled) = (event.kind, event.backfilled);
        let first = kind == EventKind::Create && !backfilled;
        let reason = match kind {
            EventKind::Delete => "deleted",
            _ => "superseded",
        };
        let Read {
            entry,
            followup,
            unread,
            partial,
        } = self.read(cursor, event).await?;
        match followup {
            Some((followup, reason)) => {
                store::add_followup(&self.db, &followup, reason).await?;
                self.copier.followups.notify_one();
            }
            None if first => {}
            // Fetched again, and nothing says that the text changed.
            None if unread && kind == EventKind::Create => {}
            None => {
                let reason = if unread { "unreadable_edit" } else { reason };
                store::skip_followups(&self.db, &message_id, reason).await?;
            }
        }
        match entry {
            // Fetched later, so an edit or a deletion before it may be missing.
            Some(entry) if !backfilled => worker::queue(&self.db, &self.copier, entry).await?,
            _ if first => {}
            _ => {
                let waiting = Waiting::Message(&message_id);
                self.drop_waiting(waiting, reason).await?;
            }
        }
        if kind == EventKind::Delete {
            self.cancel_deleted(&message_id).await?;
        }
        Ok(!unread && !partial)
    }

    /// The entry that left of a message, if it has not ended.
    async fn sent_entry(&self, message_id: &str) -> Result<Option<Dispatch>, ReadError> {
        let rows = store::dispatches(&self.db, &[message_id.to_owned()]).await?;
        Ok(rows
            .into_iter()
            .find(|row| row.environment == Environment::Simulation && row.is_followed()))
    }

    /// Whether a message was posted after the text that opened this trade. That
    /// text can be an edit of something that was no entry before.
    async fn is_after_entry(
        &self,
        trade: Option<&Dispatch>,
        posted_at: OffsetDateTime,
    ) -> Result<bool, ReadError> {
        let Some(trade) = trade else {
            return Ok(false);
        };
        let Some(known) = store::signal(&self.db, &trade.message_id).await? else {
            return Ok(false);
        };
        let edited_at = trade.id.rsplit_once("-e");
        let edited_at = edited_at.and_then(|(_, ms)| ms.parse().ok().and_then(from_ms));
        Ok(posted_at > edited_at.unwrap_or(known.signal.posted_at))
    }

    /// A deleted entry only loses its waiting orders. A position stays, with its
    /// stop-loss and take-profits.
    async fn cancel_deleted(&self, message_id: &str) -> Result<(), ReadError> {
        let Some(sent) = self.sent_entry(message_id).await? else {
            return Ok(());
        };
        let signal = store::signal(&self.db, message_id).await?;
        // A deletion has no time. The broker refuses one from before the trade.
        let now = OffsetDateTime::now_utc();
        let deletion = NewFollowup {
            id: format!("simulation:{message_id}-d"),
            message_id: message_id.to_owned(),
            target_message_id: Some(message_id.to_owned()),
            channel_id: sent.channel_id,
            environment: Environment::Simulation,
            link: Link::Delete,
            actions: vec![Action::Cancel],
            config_version: sent.config_version,
            posted_at: signal.map_or(now, |known| known.signal.posted_at.max(now)),
            edited_at: None,
        };
        store::add_followup(&self.db, &deletion, None).await?;
        self.copier.followups.notify_one();
        Ok(())
    }

    /// What the edit of an entry that left asks for, if anything.
    async fn change(
        &self,
        signal: &Signal<Outcome>,
        readings: &Readings,
    ) -> Result<Option<(NewFollowup, Option<&'static str>)>, ReadError> {
        let Some(edited_at) = signal.edited_at else {
            return Ok(None);
        };
        let Some(sent) = self.sent_entry(&signal.id).await? else {
            return Ok(None);
        };
        let id = worker::row_id(&signal.id, Some(edited_at));
        // This text is the one that was sent, read again.
        if sent.id == id {
            return Ok(None);
        }
        let Ok(intent) = serde_json::from_str::<Intent>(&sent.intent) else {
            return Err(CopierStoreError::InvalidData.into());
        };
        let earlier = store::followups_of(&self.db, &signal.id).await?;
        let moved = earlier.iter().any(|row| {
            let actions = &row.request.actions;
            row.request.id != id && actions.iter().any(|a| matches!(a, Action::UpdateSl(_)))
        });
        let known = sent.result != OUTCOME_UNKNOWN;
        let Some((actions, reason)) =
            change_of(&intent, readings.of(sent.config_version), known, moved)
        else {
            return Ok(None);
        };
        let late = signal.backfilled || signal.received_at - edited_at > worker::MAX_AGE;
        let change = NewFollowup {
            id,
            message_id: signal.id.clone(),
            target_message_id: Some(signal.id.clone()),
            channel_id: signal.channel_id.clone(),
            environment: Environment::Simulation,
            link: Link::Edit,
            actions,
            config_version: sent.config_version,
            // It is as old as the edit, not as the entry.
            posted_at: edited_at.max(signal.posted_at),
            edited_at: Some(edited_at),
        };
        Ok(Some((change, reason.or(late.then_some("late")))))
    }

    /// Store the signal in a message, and return what may have to be sent. One
    /// that should have been read but was not leaves a gap in its channel.
    async fn read(&self, cursor: &Cursor, event: Event) -> Result<Read, ReadError> {
        // A signal stays the last one after it is deleted: a follow-up then
        // finds a trade that is gone, not an older one.
        if event.kind == EventKind::Delete {
            return Ok(Read::default());
        }
        let mut message = event.message;
        let channel_id = message.channel_id.clone();
        let unread = || async {
            let saved = self.channel_gap(cursor, &channel_id, event.seq);
            saved.await.map(|()| Read {
                unread: true,
                ..Read::default()
            })
        };
        // ponytail: verified and compiled again for every message, a few
        // milliseconds for each version. A cache may only ever hold the
        // compiled template, never the check.
        let (active, is_revoked) = match ApprovedConfig::load(&self.db, &channel_id).await {
            Ok(active) => (active, false),
            Err(ApprovalError::Revoked) => (None, true),
            Err(error) => {
                refused(error)?;
                // Whom it allows is not known, so nobody is.
                return unread().await;
            }
        };
        let mut open = store::open_dispatches(&self.db, Some(&channel_id)).await?;
        open.retain(|row| row.environment == Environment::Simulation);
        // Its device was revoked: no entry leaves, but what the version reads
        // still counts for the trades that are open, also those of another one.
        let revoked = if is_revoked && !open.is_empty() {
            let Some(channel) = store::channel(&self.db, &channel_id).await? else {
                return unread().await;
            };
            match channel.active_version {
                // Stopped just now.
                None => None,
                Some(version) => match ExitConfig::load(&self.db, &channel_id, version).await {
                    Ok(config) => Some(config),
                    Err(error) => {
                        refused(error)?;
                        return unread().await;
                    }
                },
            }
        } else {
            None
        };
        let active_template = match (&active, &revoked) {
            (Some(active), _) => Some((active.version(), active.config().template())),
            (None, revoked) => revoked.as_ref().map(|r| (r.version(), r.template())),
        };
        let mut trades = BTreeMap::new();
        for row in &open {
            let version = row.config_version;
            let is_active = active_template.is_some_and(|(active, _)| active == version);
            if is_active || trades.contains_key(&version) {
                continue;
            }
            let config = match ExitConfig::load(&self.db, &channel_id, version).await {
                Ok(config) => Some(config),
                Err(error) => refused(error).map(|()| None)?,
            };
            trades.insert(version, config);
        }
        if active_template.is_none() && trades.values().all(Option::is_none) {
            return unread().await;
        }

        // From here on it may be a message that matters.
        let unread = || {
            self.copier.messages_missed();
            unread()
        };
        if message.author_id.is_none() {
            // A partial edit. An allowed author's message is stored already,
            // or it is from before a gap.
            let known = store::signal(&self.db, &message.message_id).await?;
            let Some(known) = known else {
                return Ok(Read {
                    partial: true,
                    ..Read::default()
                });
            };
            message.author_id = Some(known.signal.author_id);
        }
        let Some(mut message) = message.checked() else {
            return unread().await;
        };
        let readings = Readings {
            active: active_template
                .map(|(version, template)| (version, link::read(template, &mut message))),
            trades: trades
                .iter()
                .map(|(version, config)| {
                    let read = |c: &ExitConfig| link::read(c.template(), &mut message);
                    (*version, config.as_ref().map(read))
                })
                .collect(),
        };
        if !readings.author_is_allowed() {
            return Ok(Read::default());
        }
        let Some(posted_at) = from_ms(message.created_at_ms) else {
            return unread().await;
        };

        let disagree = readings.disagree();
        let mut target = None;
        let mut no_target = None;
        if readings.all().any(is_followup) {
            let known = store::signal(&self.db, &message.message_id).await?;
            let reply_to = message.reply_to.as_deref();
            let covered = active.as_ref().is_none_or(|a| a.covers(posted_at));
            let was_entry = known.is_some_and(|known| known.kind == SignalKind::Entry);
            // When they disagree it is kept as an entry, also before a retry.
            if was_entry && !disagree {
                // An edited entry is about itself, not about the one before it.
                no_target = Some("edited_entry");
            } else if let Some(kept) = store::followup_target(&self.db, &message.message_id).await?
            {
                // Found when nothing was missing yet. A gap since then says
                // nothing about it.
                target = Some(kept);
            } else {
                let author = &message.author_id;
                let candidate = if reply_to.is_none() && !covered {
                    // An approval is a gap.
                    Candidate::Gap
                } else {
                    link::stored_candidate(&self.db, &channel_id, author, posted_at, reply_to)
                        .await?
                };
                match link::target(candidate) {
                    Ok(entry) => target = Some(entry),
                    Err(none) => no_target = Some(none.code()),
                }
            }
        }
        let trade = target
            .as_ref()
            .and_then(|target| open.iter().find(|row| row.message_id == *target));
        let trade_version = trade.map(|row| row.config_version);
        let Some((version, outcome)) = readings.outcome(trade_version) else {
            return unread().await;
        };
        let edited_at = message.edited_at_ms.and_then(from_ms);
        let now = OffsetDateTime::now_utc();

        let mut followup = None;
        if let Some((version, actions)) = readings.followup(trade_version) {
            let reason = if disagree {
                Some(DISAGREE)
            } else if no_target.is_some() {
                no_target
            } else if let Some(wanted) = trade_version {
                if wanted != version {
                    Some(readings.why_not(wanted))
                } else if event.backfilled || now - posted_at > worker::MAX_AGE {
                    // The owner chose that a close of the whole trade is never
                    // too late for the trade it is about.
                    if !actions.contains(&Action::CloseAll) {
                        Some("late")
                    } else if self.is_after_entry(trade, posted_at).await? {
                        None
                    } else {
                        Some("before_entry")
                    }
                } else {
                    None
                }
            } else {
                let rows = store::dispatches(&self.db, target.as_slice()).await?;
                let traded = rows.iter().any(|row| row.trade.is_some());
                Some(if traded {
                    "no_open_trade"
                } else {
                    "target_not_traded"
                })
            };
            let request = NewFollowup {
                id: worker::row_id(&message.message_id, edited_at),
                message_id: message.message_id.clone(),
                target_message_id: target.clone(),
                channel_id: channel_id.clone(),
                environment: Environment::Simulation,
                link: match message.reply_to {
                    Some(_) => Link::Reply,
                    None => Link::LastSignal,
                },
                actions: actions.to_vec(),
                config_version: version,
                posted_at,
                edited_at,
            };
            followup = Some((request, reason));
        }
        // Only ever from the active version, with an approval that counts.
        let entry = match (&active, &readings.active) {
            (Some(config), Some((_, Outcome::Entry(intent)))) if !disagree => Some(Entry {
                message_id: message.message_id.clone(),
                channel_id: channel_id.clone(),
                posted_at,
                edited_at,
                config_version: config.version(),
                intent: intent.clone(),
            }),
            _ => None,
        };
        let about_another = is_followup(outcome);
        let signal = Signal {
            id: message.message_id,
            channel_id,
            author_id: message.author_id,
            seq: event.seq,
            instance_id: cursor.instance_id,
            posted_at,
            edited_at,
            received_at: now,
            backfilled: event.backfilled,
            signal_like: readings.all().any(link::is_signal_like),
            outcome: outcome.clone(),
            reason: if disagree {
                Some(DISAGREE.to_owned())
            } else {
                no_target.filter(|_| about_another).map(str::to_owned)
            },
            target_message_id: target.filter(|_| about_another),
            config_version: version,
        };
        store::record_signal(&self.db, &signal).await?;
        // Only now: from here on no older text leaves any more.
        if matches!(followup, None | Some((_, Some("edited_entry")))) {
            let change = self.change(&signal, &readings).await?;
            followup = change.or(followup);
        }
        Ok(Read {
            entry,
            followup,
            ..Read::default()
        })
    }
}

/// The active version reads an entry and that of an open trade a follow-up.
const DISAGREE: &str = "versions_disagree";

/// What a message asks for.
#[derive(Default)]
struct Read {
    entry: Option<Entry>,
    /// With the reason why it is not sent, if any.
    followup: Option<(NewFollowup, Option<&'static str>)>,
    /// What it says is not known.
    unread: bool,
    /// An edit of a message that is not known, without its author.
    partial: bool,
}

/// What an edit asks for of an entry that was sent as `sent`: a new stop-loss,
/// and that only for the same side and instrument, or to cancel what waits. The
/// latter only when the template reads the new text as an instruction to
/// cancel, never because it is no entry any more. Anything else in that
/// instruction, such as a close, is not for an edit. Without actions nothing is sent, and the owner hears why. `read` is how the version
/// of the trade reads the new text, `known` whether the trade is known to be
/// open and `moved` whether an earlier edit asked for another stop-loss.
fn change_of(
    sent: &Intent,
    read: Option<&Outcome>,
    known: bool,
    moved: bool,
) -> Option<(Vec<Action>, Option<&'static str>)> {
    let new = match read {
        None => return Some((vec![], Some("config_refused"))),
        Some(Outcome::Entry(new))
            if (new.side, &new.instrument) == (sent.side, &sent.instrument) =>
        {
            new
        }
        Some(Outcome::Followup { actions, .. }) if actions.contains(&Action::Cancel) => {
            return Some((vec![Action::Cancel], None))
        }
        Some(_) => return Some((vec![], Some("edited_entry"))),
    };
    if moved || new.sl != sent.sl {
        Some((vec![Action::UpdateSl(new.sl)], None))
    } else if !known {
        // It waits for the outcome. When nothing was opened the owner has to
        // know, because this text is not sent either.
        Some((vec![], None))
    } else {
        (new != sent).then_some((vec![], Some("edit_not_followed")))
    }
}

/// An error that is not about the config itself has to be tried again.
pub(super) fn refused(error: ApprovalError) -> Result<(), ReadError> {
    match error {
        ApprovalError::Store(error) if error.is_unavailable() => Err(error.into()),
        ApprovalError::Unavailable => Err(ReadError::Database("device key unavailable".into())),
        _ => Ok(()),
    }
}

fn is_followup(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Followup { .. })
}

/// One message as the active version reads it and as the versions of the open
/// trades do, without the active one among them.
struct Readings {
    active: Option<(u32, Outcome)>,
    /// `None`: the version may not be used any more.
    trades: BTreeMap<u32, Option<Outcome>>,
}

impl Readings {
    /// Newest version first.
    fn versions(&self) -> impl Iterator<Item = (u32, &Outcome)> {
        let active = self.active.iter().map(|(version, read)| (*version, read));
        let trades = self.trades.iter().rev();
        active.chain(trades.filter_map(|(version, read)| Some((*version, read.as_ref()?))))
    }

    fn all(&self) -> impl Iterator<Item = &Outcome> {
        self.versions().map(|(_, read)| read)
    }

    /// Each version has its own authors. One who was taken off the active
    /// version's list has no say about older trades either.
    fn author_is_allowed(&self) -> bool {
        let allowed = |read: &Outcome| *read != Outcome::Skipped(SkipReason::AuthorNotAllowed);
        match &self.active {
            Some((_, read)) => allowed(read),
            None => self.all().any(allowed),
        }
    }

    fn disagree(&self) -> bool {
        matches!(self.active, Some((_, Outcome::Entry(_)))) && self.all().any(is_followup)
    }

    /// The reading of `version`, if it is a follow-up. A follow-up counts only
    /// as the version that opened its trade reads it.
    fn followup_of(&self, version: Option<u32>) -> Option<(u32, &Outcome)> {
        self.versions()
            .find(|(read_by, read)| Some(*read_by) == version && is_followup(read))
    }

    /// What is stored: an entry of the active version, else the follow-up as
    /// the version of its trade reads it, else what the active version reads,
    /// or the newest one that allows the author.
    fn outcome(&self, trade: Option<u32>) -> Option<(u32, &Outcome)> {
        let active = self.active.as_ref().map(|(version, read)| (*version, read));
        let not_allowed = Outcome::Skipped(SkipReason::AuthorNotAllowed);
        active
            .filter(|(_, read)| matches!(read, Outcome::Entry(_)))
            .or_else(|| self.followup_of(trade))
            .or(active)
            .or_else(|| self.versions().find(|(_, read)| **read != not_allowed))
    }

    /// How one version reads it. `None`: it may not be used any more.
    fn of(&self, version: u32) -> Option<&Outcome> {
        self.versions()
            .find(|(read_by, _)| *read_by == version)
            .map(|(_, read)| read)
    }

    /// The follow-up to keep a row of, also when it is not sent.
    fn followup(&self, trade: Option<u32>) -> Option<(u32, &[Action])> {
        let read = self
            .followup_of(trade)
            .or_else(|| self.versions().find(|(_, read)| is_followup(read)))?;
        match read {
            (version, Outcome::Followup { actions, .. }) => Some((version, actions)),
            _ => None,
        }
    }

    /// Why the version of a trade does not count.
    fn why_not(&self, version: u32) -> &'static str {
        match self.trades.get(&version) {
            Some(None) => "config_refused",
            _ => "not_read_by_trade",
        }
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

    #[test]
    fn an_edited_entry_moves_only_its_own_stop() {
        let intent = |side: &str, instrument: &str, sl: &str, tp: &str| -> Intent {
            serde_json::from_value(serde_json::json!({
                "instrument": instrument, "side": side, "entry": "market", "sl": sl, "tps": [tp],
            }))
            .unwrap()
        };
        let sent = intent("buy", "XAUUSD", "2400", "2500");
        let of = |read: &Intent, known, moved| {
            change_of(&sent, Some(&Outcome::Entry(read.clone())), known, moved)
        };
        let to = |sl: i64| Some((vec![Action::UpdateSl(sl.into())], None));
        let nothing = |reason| Some((vec![], Some(reason)));

        let (lower, target) = (
            intent("buy", "XAUUSD", "2410", "2500"),
            intent("buy", "XAUUSD", "2400", "2600"),
        );
        for known in [true, false] {
            assert_eq!(of(&lower, known, false), to(2410));
            // Back to the first stop, after an edit that moved it.
            assert_eq!(of(&sent, known, true), to(2400));
            // Another side or instrument never moves a stop.
            for other in [
                intent("sell", "XAUUSD", "2600", "2500"),
                intent("buy", "EURUSD", "2410", "2500"),
            ] {
                assert_eq!(of(&other, known, true), nothing("edited_entry"));
            }
            let chatter = Outcome::Skipped(SkipReason::NoMatch);
            assert_eq!(
                change_of(&sent, Some(&chatter), known, true),
                nothing("edited_entry")
            );
            assert_eq!(
                change_of(&sent, None, known, true),
                nothing("config_refused")
            );
        }
        let asks = |actions: Vec<Action>| {
            let read = Outcome::Followup {
                reply_to: None,
                actions,
            };
            change_of(&sent, Some(&read), true, false)
        };
        // Only the cancel, and a close is none.
        let cancel = Some((vec![Action::Cancel], None));
        assert_eq!(asks(vec![Action::Cancel, Action::CloseAll]), cancel);
        assert_eq!(asks(vec![Action::CloseAll]), nothing("edited_entry"));
        assert_eq!(of(&sent, true, false), None);
        assert_eq!(of(&target, true, false), nothing("edit_not_followed"));
        // Whether it opened is not known, so this waits.
        assert_eq!(of(&sent, false, false), Some((vec![], None)));
    }

    #[test]
    fn a_follow_up_counts_as_the_version_of_its_trade_reads_it() {
        let intent = serde_json::from_value(serde_json::json!({
            "instrument": "XAUUSD", "side": "buy", "entry": "market", "sl": "2400", "tps": ["2500"],
        }));
        let entry = Outcome::Entry(intent.unwrap());
        let says = |action| Outcome::Followup {
            reply_to: None,
            actions: vec![action],
        };
        let (close, cancel) = (says(Action::CloseAll), says(Action::Cancel));
        let chatter = Outcome::Skipped(SkipReason::NoMatch);
        let stranger = Outcome::Skipped(SkipReason::AuthorNotAllowed);
        let of = |active: Option<&Outcome>, trades: &[(u32, Option<&Outcome>)]| Readings {
            active: active.map(|read| (3, read.clone())),
            trades: trades.iter().map(|(v, read)| (*v, read.cloned())).collect(),
        };
        let stored = |r: &Readings, trade| r.outcome(trade).map(|(v, read)| (v, read.clone()));
        let row = |r: &Readings, trade| r.followup(trade).map(|(v, actions)| (v, actions[0]));

        // The trade's own version comes before the active one.
        let both = of(Some(&close), &[(1, Some(&cancel)), (2, Some(&chatter))]);
        assert_eq!(stored(&both, Some(1)), Some((1, cancel.clone())));
        assert_eq!(row(&both, Some(1)), Some((1, Action::Cancel)));
        assert_eq!(row(&both, Some(3)), Some((3, Action::CloseAll)));
        // That version does not read it so: kept as the active one reads it.
        assert_eq!(stored(&both, Some(2)), Some((3, close.clone())));
        assert_eq!(row(&both, Some(2)), Some((3, Action::CloseAll)));
        assert_eq!(both.why_not(2), "not_read_by_trade");
        let refused = of(Some(&close), &[(1, None)]);
        assert_eq!(row(&refused, Some(1)), Some((3, Action::CloseAll)));
        assert_eq!(refused.why_not(1), "config_refused");

        // An entry for one and a follow-up for another.
        let mixed = of(Some(&entry), &[(1, Some(&close))]);
        assert!(mixed.disagree() && !both.disagree());
        assert_eq!(stored(&mixed, Some(1)), Some((3, entry.clone())));
        // An older version that cannot read it does not matter.
        assert!(!of(Some(&entry), &[(1, Some(&chatter))]).disagree());

        // Taken off the active list, or known to one older version only.
        assert!(!of(Some(&stranger), &[(1, Some(&close))]).author_is_allowed());
        let stopped = of(None, &[(1, Some(&close)), (2, Some(&stranger))]);
        assert!(stopped.author_is_allowed());
        assert_eq!(stored(&stopped, None), Some((1, close)));
        assert!(!of(None, &[(1, Some(&stranger)), (2, None)]).author_is_allowed());
    }
}
