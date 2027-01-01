//! Sends the entries the reader read to the broker, and keeps what is known
//! about them up to date. Simulation only: [`open_request`], the one place
//! that makes an order, refuses production.
//!
//! Three tasks, of which [`followups`] is one. The sender hands over one entry
//! at a time and waits for its outcome. The keeper asks the broker about
//! everything that has not ended and cancels what a stopped channel left
//! resting, also while the sender waits. A lost answer is never guessed: the
//! broker is asked before anything is sent again.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use jarvis_copier_protocol::{
    BrokerError, EnvironmentStatus, FollowupReply, Issue, MessageId, OpenReply, OpenRequest,
    StatusReply, StrategyId, TradeIssue, TradePhase, TradeReply, TradeStatus,
};
use jarvis_signal_template::Intent;
use jarvis_store::Database;
use serde::Serialize;
use serde_json::Value;
use std::sync::atomic::Ordering;
use time::OffsetDateTime;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, timeout, Instant};
use uuid::Uuid;

use super::broker::{BrokerClient, BrokerFailure};
use super::config::{ApprovalError, ApprovedConfig, ExitConfig};
use super::followups;
use super::reader::{bounded, caught, is_news, ReadError};
use super::store::{self, CopierStoreError, Dispatch, Environment, NewDispatch, Settled, Waiting};
use super::{Copier, CLOCK_DIFFERENCE};
use crate::notify::{CopierAlert, Notifier, NotifyEvent};

/// The age at which a message is not sent any more, also after an edit. The
/// broker applies the limit of the mandate, which may be lower.
pub(super) const MAX_AGE: time::Duration = time::Duration::seconds(600);
/// When an attempt is this old, its message is too old to be sent again.
const ATTEMPT_OVER: time::Duration =
    time::Duration::seconds(MAX_AGE.whole_seconds() + 2 * CLOCK_DIFFERENCE.whole_seconds());
const QUEUE: usize = 32;
/// For loading the config with the gate held.
pub(super) const LOAD_LIMIT: Duration = Duration::from_secs(2);
/// For one write with the gate held.
pub(super) const WRITE_LIMIT: Duration = Duration::from_secs(1);
/// Between two tries of one entry or follow-up.
pub(super) const RETRY: Duration = Duration::from_secs(2);
/// Between two rounds of the keeper, and right after a stop.
pub(super) const ROUND: Duration = Duration::from_secs(15);
const STOP_ROUND: Duration = Duration::from_secs(3);
/// Between two alerts about trades that are not confirmed, in milliseconds.
const UNCONFIRMED_AGAIN: u64 = 600_000;
/// The broker reads its trades up to 30 seconds apart, so in one outage they
/// were not all confirmed at the same moment. In milliseconds.
const SAME_OUTAGE: u64 = 60_000;

/// How patient the keeper is. The tests have less time.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// After this long the owner hears that a stop, a halt, a follow-up or a
    /// close is not confirmed.
    pub unconfirmed: Duration,
    /// The same for the stop-loss of an open trade, or what its entries did.
    /// The broker itself looks only every 5 to 30 seconds.
    pub unread: Duration,
    /// After this long the owner hears that the broker does not answer.
    pub silence: Duration,
    /// Between two looks at the broker's own list of trades, and at the
    /// approvals of the channels with an open trade.
    pub compare: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            unconfirmed: Duration::from_secs(120),
            unread: Duration::from_secs(120),
            silence: Duration::from_secs(300),
            compare: Duration::from_secs(60),
        }
    }
}

/// An entry from a message that was just read. It is only ever made from the
/// stream, never from the database.
pub(super) struct Entry {
    pub message_id: String,
    pub channel_id: String,
    pub posted_at: OffsetDateTime,
    pub edited_at: Option<OffsetDateTime>,
    /// The version that read it.
    pub config_version: u32,
    pub intent: Intent,
}

impl Entry {
    fn row_id(&self) -> String {
        row_id(&self.message_id, self.edited_at)
    }
}

/// The id of the row for one text of a message.
pub(super) fn row_id(message_id: &str, edited_at: Option<OffsetDateTime>) -> String {
    match edited_at {
        Some(at) => format!("simulation:{message_id}-e{}", ms(at)),
        None => format!("simulation:{message_id}"),
    }
}

pub(super) fn ms(at: OffsetDateTime) -> u64 {
    u64::try_from(at.unix_timestamp_nanos() / 1_000_000).unwrap_or_default()
}

pub(super) fn strategy(channel_id: &str) -> Option<StrategyId> {
    StrategyId::try_from(format!("dc-{channel_id}")).ok()
}

fn wire(environment: Environment) -> jarvis_copier_protocol::Environment {
    match environment {
        Environment::Simulation => jarvis_copier_protocol::Environment::Simulation,
        Environment::Production => jarvis_copier_protocol::Environment::Production,
    }
}

/// The only place that makes an order. It takes a verified config and a
/// message from the stream, and refuses with a fixed code. Its message id is
/// always that of the message itself, also for an edit: the broker opens at
/// most one trade for it.
fn open_request(
    config: &ApprovedConfig,
    entry: &Entry,
    environment: Environment,
    now: OffsetDateTime,
) -> Result<OpenRequest, &'static str> {
    if environment != Environment::Simulation {
        return Err("production_off");
    }
    if entry.config_version != config.version() {
        return Err("config_changed");
    }
    if !config.covers(entry.posted_at) {
        return Err("before_approval");
    }
    if now - entry.posted_at > MAX_AGE {
        return Err("too_old");
    }
    if entry.posted_at - now > CLOCK_DIFFERENCE {
        return Err("from_the_future");
    }
    let mut intent = entry.intent.clone();
    let contracts = &config.config().symbols().simulation;
    intent.instrument = contracts
        .get(&intent.instrument)
        .ok_or("no_contract")?
        .clone();
    Ok(OpenRequest {
        strategy_id: strategy(&entry.channel_id).ok_or("invalid_id")?,
        environment: wire(environment),
        message_id: MessageId::try_from(entry.message_id.clone()).map_err(|_| "invalid_id")?,
        posted_at_ms: ms(entry.posted_at),
        edited_at_ms: entry.edited_at.map(ms),
        intent,
    })
}

/// Start sending; once per process, before the reader.
pub fn start(
    db: Database,
    copier: Arc<Copier>,
    broker: Arc<BrokerClient>,
    notifier: Notifier,
    limits: Limits,
) {
    let (queue, entries) = mpsc::channel(QUEUE);
    if copier.entries.set(queue).is_err() {
        return;
    }
    let desk = Desk {
        db,
        copier,
        broker,
        notifier,
    };
    tokio::spawn(desk.clone().send(entries));
    tokio::spawn(followups::Sender::new(desk.clone(), limits).run());
    tokio::spawn(Keeper::new(desk, limits).run());
}

/// Queue an entry, unless it is known already. Without a worker nothing
/// happens.
pub(super) async fn queue(
    db: &Database,
    copier: &Copier,
    entry: Entry,
) -> Result<(), CopierStoreError> {
    let Some(queue) = copier.entries.get() else {
        return Ok(());
    };
    let row = NewDispatch {
        id: entry.row_id(),
        message_id: entry.message_id.clone(),
        channel_id: entry.channel_id.clone(),
        environment: Environment::Simulation,
        config_version: entry.config_version,
        intent: entry.intent.clone(),
        edited_at: entry.edited_at,
    };
    if store::add_entry(db, &row).await? && queue.try_send(entry).is_err() {
        tracing::warn!("a copied entry is not sent: too many are waiting");
        store::skip(db, &row.id, "queue_full").await?;
    }
    Ok(())
}

/// What the broker says about one message.
#[derive(Debug, PartialEq)]
enum Look {
    /// It can still change.
    Running,
    Found(Box<TradeStatus>),
    /// No trade, and no earlier request opens one any more.
    NotOpened,
    /// No trade, but the ledger does not go back to when it was sent, so there
    /// may be a position.
    Lost,
}

fn look(reply: TradeReply, sent_at: OffsetDateTime) -> Look {
    match reply.trade {
        _ if reply.running => Look::Running,
        Some(trade) => Look::Found(Box::new(trade)),
        None if ms(sent_at) > reply.ledger_since_ms => Look::NotOpened,
        None => Look::Lost,
    }
}

/// Whether the broker may do the same request later.
pub(super) fn is_passing(failure: BrokerFailure) -> bool {
    match failure {
        BrokerFailure::Refused(error) => matches!(
            error,
            BrokerError::Busy
                | BrokerError::NotReconciled
                | BrokerError::ExchangeUnavailable
                | BrokerError::StateUnavailable
                | BrokerError::LedgerTooNew
        ),
        _ => true,
    }
}

/// The fixed code of a broker answer.
pub(super) fn code(answer: impl Serialize) -> String {
    match serde_json::to_value(answer) {
        Ok(Value::String(code)) => code,
        Ok(answer) => answer["code"].as_str().unwrap_or("unknown").to_owned(),
        Err(_) => "unknown".to_owned(),
    }
}

/// Without the times of the last reads: those change with every look, and
/// then every look would write the row.
fn to_json(trade: &TradeStatus) -> Result<String, ReadError> {
    let trade = TradeStatus {
        stop_confirmed_at_ms: None,
        read_at_ms: None,
        ..trade.clone()
    };
    serde_json::to_string(&trade).map_err(|_| ReadError::Database("trade".into()))
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    Done,
    Again,
}

#[derive(Clone)]
pub(super) struct Desk {
    pub db: Database,
    pub copier: Arc<Copier>,
    pub broker: Arc<BrokerClient>,
    pub notifier: Notifier,
}

impl Desk {
    /// The sender. An entry that has to be tried again goes behind the others.
    async fn send(self, mut entries: mpsc::Receiver<Entry>) {
        let mut waiting: VecDeque<(Instant, Entry)> = VecDeque::new();
        loop {
            while waiting.len() < QUEUE {
                let Ok(entry) = entries.try_recv() else { break };
                waiting.push_back((Instant::now(), entry));
            }
            let now = Instant::now();
            let ready = waiting.iter().position(|(from, _)| *from <= now);
            let Some((_, entry)) = ready.and_then(|index| waiting.remove(index)) else {
                let next = waiting.iter().map(|(from, _)| *from).min();
                tokio::select! {
                    entry = entries.recv(), if waiting.len() < QUEUE => match entry {
                        Some(entry) => waiting.push_back((now, entry)),
                        None => return,
                    },
                    () = sleep_until(next.unwrap_or(now)), if next.is_some() => {}
                }
                continue;
            };
            match caught(async { Ok(self.deliver(&entry).await) }).await {
                Ok(Next::Done) => {}
                Ok(Next::Again) => waiting.push_back((Instant::now() + RETRY, entry)),
                Err(_) => {
                    tracing::error!("sending a copied entry failed; the broker is asked about it");
                }
            }
        }
    }

    /// Try an entry once.
    async fn deliver(&self, entry: &Entry) -> Next {
        if OffsetDateTime::now_utc() - entry.posted_at > MAX_AGE {
            // Does nothing when it was sent: then the keeper finds its outcome.
            return self.skip(entry, "too_old").await;
        }
        match self.nothing_runs(&entry.row_id()).await {
            Ok(true) => self.attempt(entry).await,
            Ok(false) | Err(_) => Next::Again,
        }
    }

    /// Whether the broker is done with every entry sent before, so that there
    /// is never more than one. `own` can then be sent again if it did not open
    /// a trade.
    async fn nothing_runs(&self, own: &str) -> Result<bool, ReadError> {
        let open = bounded(store::open_dispatches(&self.db, None)).await?;
        for row in open.iter().filter(|r| r.result == store::OUTCOME_UNKNOWN) {
            let asked = OffsetDateTime::now_utc();
            match self.look(row).await {
                Ok(Look::Running) | Err(_) => return Ok(false),
                Ok(Look::Found(trade)) => self.found(row, &trade, asked).await?,
                Ok(Look::NotOpened) if row.id == own => {
                    bounded(store::mark_unsent(&self.db, own, row.t_sent)).await?;
                }
                // The keeper's, which also tells the owner.
                Ok(Look::NotOpened | Look::Lost) => {}
            }
        }
        Ok(true)
    }

    async fn skip(&self, entry: &Entry, reason: &str) -> Next {
        // When this fails the keeper gives the row up once it is too old.
        let _ = timeout(WRITE_LIMIT, store::skip(&self.db, &entry.row_id(), reason)).await;
        Next::Done
    }

    /// Send the entry if it may still leave.
    async fn attempt(&self, entry: &Entry) -> Next {
        let id = entry.row_id();
        let Some(gate) = self.copier.gate.enter().await else {
            return Next::Again;
        };
        if self.copier.gate.is_stopped(&entry.channel_id) {
            return self.skip(entry, "stopped").await;
        }
        // An edit or a deletion may be on its way.
        if !self.copier.is_caught_up() {
            return Next::Again;
        }
        let load = ApprovedConfig::load(&self.db, &entry.channel_id);
        let config = match timeout(LOAD_LIMIT, load).await {
            Ok(Ok(Some(config))) => config,
            Ok(Ok(None)) => return self.skip(entry, "stopped").await,
            Ok(Err(error)) if !error.is_unavailable() => {
                return self.skip(entry, "not_approved").await
            }
            Ok(Err(_)) | Err(_) => return Next::Again,
        };
        let now = OffsetDateTime::now_utc();
        let request = match open_request(&config, entry, Environment::Simulation, now) {
            Ok(request) => request,
            Err(reason) => return self.skip(entry, reason).await,
        };
        match timeout(WRITE_LIMIT, store::mark_sent(&self.db, &id, now)).await {
            Ok(Ok(true)) => {}
            // An edit or a deletion took its place.
            Ok(Ok(false)) => return Next::Done,
            // It may be written. Nothing was sent, which the broker confirms.
            Ok(Err(_)) | Err(_) => return Next::Again,
        }
        let handed_over = self.broker.open(&request).await;
        drop(gate);

        let reply = match handed_over {
            Ok(answer) => answer.wait().await,
            Err(failure) => Err(failure),
        };
        let (result, reason, trade) = match reply {
            Ok(OpenReply::Accepted { trade }) => ("accepted", None, Some(trade)),
            Ok(OpenReply::Duplicate { trade }) => ("duplicate", None, Some(trade)),
            Ok(OpenReply::Rejected { reason }) => ("rejected", Some(code(reason)), None),
            // The broker may be at it, or failed halfway with orders sent. It
            // is asked before the next try.
            Err(
                BrokerFailure::TimedOut
                | BrokerFailure::Unknown
                | BrokerFailure::Refused(BrokerError::StateUnavailable),
            ) => return Next::Again,
            Err(failure) if is_passing(failure) => {
                let _ = bounded(store::mark_unsent(&self.db, &id, now)).await;
                return Next::Again;
            }
            Err(BrokerFailure::Refused(error)) => ("failed", Some(code(error)), None),
            Err(BrokerFailure::Unreachable) => return Next::Again,
        };
        tracing::info!(result, ?reason, "the broker answered a copied entry");
        let Ok(trade) = trade.as_deref().map(to_json).transpose() else {
            return Next::Done;
        };
        let settled = Settled {
            result,
            reason: reason.as_deref(),
            trade: trade.as_deref(),
        };
        let now = OffsetDateTime::now_utc();
        // When this fails the keeper finds the outcome.
        let _ = bounded(store::settle(&self.db, &id, &settled, now)).await;
        // The channel may have been stopped meanwhile.
        self.copier.attention.notify_one();
        Next::Done
    }

    async fn look(&self, row: &Dispatch) -> Result<Look, BrokerFailure> {
        let invalid = BrokerFailure::Refused(BrokerError::InvalidRequest);
        let strategy = strategy(&row.channel_id).ok_or(invalid)?;
        let message = MessageId::try_from(row.message_id.clone()).map_err(|_| invalid)?;
        let environment = wire(row.environment);
        let reply = self.broker.trade(&strategy, environment, &message, None);
        let reply = reply.await?;
        Ok(look(reply, row.t_sent))
    }

    /// Store the trade the broker reports for a row. `asked` is from before
    /// the question.
    async fn found(
        &self,
        row: &Dispatch,
        trade: &TradeStatus,
        asked: OffsetDateTime,
    ) -> Result<(), ReadError> {
        let json = to_json(trade)?;
        if row.result == store::OUTCOME_UNKNOWN {
            let settled = Settled {
                result: "accepted",
                reason: None,
                trade: Some(&json),
            };
            bounded(store::settle(&self.db, &row.id, &settled, asked)).await?;
        } else if row.trade.as_ref() != Some(&json) {
            bounded(store::update_trade(&self.db, &row.id, &json, asked)).await?;
        }
        Ok(())
    }

    /// Whether the alert is on its way, `None` while it is unknown whose
    /// phones it is for.
    pub async fn alert(&self, alert: CopierAlert) -> Option<bool> {
        let event = NotifyEvent::Copier(alert);
        match timeout(LOAD_LIMIT, jarvis_identity::first_user(&self.db)).await {
            Ok(Ok(Some(owner))) => Some(self.notifier.notify_user(event, owner.id)),
            Ok(Ok(None)) => Some(self.notifier.notify(event)),
            Ok(Err(_)) | Err(_) => None,
        }
    }
}

/// The cancel of what one trade left resting when its channel was stopped.
struct StopCancel {
    /// Its own for every stop and every trade: the broker looks for an id in
    /// all trades of the channel. Only a retry of this cancel uses it again.
    id: MessageId,
    since: Instant,
    /// The broker has it and keeps trying by itself.
    recorded: bool,
    /// Why it was not taken, each logged once.
    refused: Vec<BrokerFailure>,
}

struct Keeper {
    desk: Desk,
    limits: Limits,
    /// By dispatch row.
    stops: HashMap<String, StopCancel>,
    /// What the owner was told, and about which row.
    told: BTreeSet<(CopierAlert, String)>,
    /// Alerts that are not on their way yet. One covers every row it is about.
    // ponytail: in memory, so a crash in the minute they can wait loses them.
    due: BTreeSet<CopierAlert>,
    /// Those of them that went out without the owner's phones.
    without_phones: BTreeSet<CopierAlert>,
    /// Since when a halt of an account is not known to be finished.
    halting_since: [Option<Instant>; 2],
    /// Whether the broker said that the account is halted.
    halted: [bool; 2],
    silent_since: Option<Instant>,
    compared: Option<Instant>,
    approvals_checked: Option<Instant>,
    /// Since when the broker is closing a position that is still there.
    closing_since: HashMap<String, Instant>,
    /// Since when the broker has not confirmed a trade, in its milliseconds.
    unconfirmed_since: HashMap<String, u64>,
    /// When the owner was last told of them, and from which last confirmation
    /// on a trade is not part of that. `None` once all are confirmed again.
    // ponytail: in memory, so after a restart of Core they are told again, or
    // not told to be confirmed again.
    unconfirmed_told: Option<(u64, u64)>,
    /// A trade was gone from the broker's ledger since then, so it is not true
    /// that all are confirmed again.
    gone_since_told: bool,
}

impl Keeper {
    fn new(desk: Desk, limits: Limits) -> Self {
        Self {
            desk,
            limits,
            stops: HashMap::new(),
            told: BTreeSet::new(),
            due: BTreeSet::new(),
            without_phones: BTreeSet::new(),
            halting_since: [None; 2],
            halted: [false; 2],
            silent_since: None,
            compared: None,
            approvals_checked: None,
            closing_since: HashMap::new(),
            unconfirmed_since: HashMap::new(),
            unconfirmed_told: None,
            gone_since_told: false,
        }
    }

    async fn run(mut self) {
        let mut logged = None;
        loop {
            let followed = caught(self.round()).await;
            // Also while the database is down.
            let compared = caught(self.compare()).await;
            let approved = caught(self.check_approvals()).await;
            match followed.and(compared).and(approved) {
                Ok(()) => logged = None,
                Err(error) if is_news(&mut logged, &error) => {
                    tracing::warn!(?error, "the copier cannot follow its trades; trying again");
                }
                Err(_) => {}
            }
            self.send_due().await;
            // Once the owner knows, there is no hurry any more.
            let limit = self.limits.unconfirmed;
            let hurry = self.stops.values().any(|s| s.since.elapsed() <= limit);
            let pause = if hurry { STOP_ROUND } else { ROUND };
            let _ = timeout(pause, self.desk.copier.attention.notified()).await;
        }
    }

    async fn send_due(&mut self) {
        for alert in self.due.clone() {
            match self.desk.alert(alert).await {
                Some(true) => {
                    self.due.remove(&alert);
                    self.without_phones.remove(&alert);
                }
                // The notifier takes one of a kind per minute.
                Some(false) => {}
                // A halt does not wait for the database: once without the
                // phones, which still get it later.
                None => {
                    let halt = matches!(
                        alert,
                        CopierAlert::HaltUnconfirmed | CopierAlert::HaltUnanswered
                    );
                    if halt
                        && !self.without_phones.contains(&alert)
                        && self.desk.notifier.notify(NotifyEvent::Copier(alert))
                    {
                        self.without_phones.insert(alert);
                    }
                }
            }
        }
    }

    /// Tell the owner, once for every row it is about.
    fn tell(&mut self, alert: CopierAlert, about: &str) {
        if self.told.insert((alert, about.to_owned())) {
            tracing::warn!(?alert, about, "the copier needs the owner");
            self.due.insert(alert);
        }
    }

    async fn round(&mut self) -> Result<(), ReadError> {
        let desk = self.desk.clone();
        let now = OffsetDateTime::now_utc();
        // Also those whose text is gone after a restart.
        let old = Waiting::Before(now - ATTEMPT_OVER);
        bounded(store::skip_waiting(&desk.db, old, "too_old")).await?;
        let mut open = bounded(store::open_dispatches(&desk.db, None)).await?;
        open.retain(|row| row.result != store::PENDING);
        self.closing_since
            .retain(|id, _| open.iter().any(|row| row.id == *id));
        self.unconfirmed_since
            .retain(|id, _| open.iter().any(|row| row.id == *id));
        let channels = bounded(store::channels(&desk.db)).await?;
        let active: BTreeSet<String> = channels
            .into_iter()
            .filter(|channel| channel.active_version.is_some())
            .map(|channel| channel.id)
            .filter(|id| !desk.copier.gate.is_stopped(id))
            .collect();

        // Entries of a stopped channel that may still fill.
        let left: BTreeSet<String> = open
            .iter()
            .filter(|row| !active.contains(&row.channel_id) && row.may_rest())
            .map(|row| row.id.clone())
            .collect();
        self.stops.retain(|id, _| left.contains(id));
        // A later stop of the same trade is told again.
        self.told
            .retain(|(alert, row)| *alert != CopierAlert::StopUnconfirmed || left.contains(row));
        for id in &left {
            let stop = match self.stops.get(id) {
                Some(stop) => stop,
                None => {
                    let stop = StopCancel::new()?;
                    self.stops.entry(id.clone()).or_insert(stop)
                }
            };
            if stop.since.elapsed() > self.limits.unconfirmed {
                self.tell(CopierAlert::StopUnconfirmed, id);
            }
        }
        // They come first, so a slow answer about another trade does not
        // delay them.
        open.sort_by_key(|row| !left.contains(&row.id));

        // ponytail: one question at a time. Ask side by side if there are ever
        // so many open trades that a round takes long.
        let mut answered = true;
        let mut all_known = true;
        let mut late = Vec::new();
        for row in &open {
            match self.follow(row, left.contains(&row.id), &mut late).await? {
                None => {}
                // That is an answer: the halt has its own alert. But it says
                // nothing about the trade.
                Some(BrokerFailure::Refused(BrokerError::LedgerTooNew)) => all_known = false,
                // The next ones would take as long.
                Some(BrokerFailure::Unreachable | BrokerFailure::TimedOut) => {
                    answered = false;
                    break;
                }
                Some(_) => answered = false,
            }
        }
        if answered {
            self.silent_since = None;
            self.told
                .remove(&(CopierAlert::BrokerSilent, String::new()));
        } else if self.silent_since.get_or_insert_with(Instant::now).elapsed() > self.limits.silence
        {
            self.tell(CopierAlert::BrokerSilent, "");
        }
        let now = ms(OffsetDateTime::now_utc());
        self.tell_unconfirmed(&late, answered && all_known, now);
        Ok(())
    }

    /// Bring one row up to date. Returns why the broker gave no answer, and
    /// adds to `late` since when the trade is not confirmed, if that is too long.
    async fn follow(
        &mut self,
        row: &Dispatch,
        stopped: bool,
        late: &mut Vec<u64>,
    ) -> Result<Option<BrokerFailure>, ReadError> {
        let desk = self.desk.clone();
        let asked = OffsetDateTime::now_utc();
        let look = match desk.look(row).await {
            Ok(look) => look,
            Err(failure) => return Ok(Some(failure)),
        };
        match look {
            Look::Running => {}
            Look::Found(trade) => {
                desk.found(row, &trade, asked).await?;
                self.check_close(row, &trade);
                let now = ms(OffsetDateTime::now_utc());
                let time = self.unconfirmed(&row.id, &trade, now);
                late.extend(time.map(|time| now.saturating_sub(time)));
                if stopped && trade.phase != TradePhase::Closed && trade.entries_resting {
                    self.cancel(row).await?;
                }
            }
            Look::NotOpened | Look::Lost if row.trade.is_some() => {
                if bounded(store::mark_gone(&desk.db, &row.id, asked)).await? {
                    self.tell(CopierAlert::TradeGone, &row.id);
                    self.gone_since_told = self.unconfirmed_told.is_some();
                }
            }
            // Until then the sender may send it again.
            Look::NotOpened if asked - row.t_sent > ATTEMPT_OVER => {
                let settled = Settled {
                    result: "not_opened",
                    reason: None,
                    trade: None,
                };
                bounded(store::settle(&desk.db, &row.id, &settled, asked)).await?;
            }
            Look::NotOpened => {}
            Look::Lost => self.tell(CopierAlert::OutcomeLost, &row.id),
        }
        Ok(None)
    }

    /// Whether the broker gets a position closed. It can also fail without
    /// saying so: when it cannot read the exchange, or when the position holds
    /// someone else's quantity and may have no stop-loss. Told once for each
    /// trade, because the issue can come and go.
    fn check_close(&mut self, row: &Dispatch, trade: &TradeStatus) {
        let is_closing = trade.phase == TradePhase::Closing && !trade.remaining.is_zero();
        let is_late = if is_closing {
            let since = self.closing_since.entry(row.id.clone());
            since.or_insert_with(Instant::now).elapsed() > self.limits.unconfirmed
        } else {
            self.closing_since.remove(&row.id);
            false
        };
        let has_failed =
            trade.issue == Some(TradeIssue::CloseFailed) && trade.phase != TradePhase::Closed;
        if is_late || has_failed {
            self.tell(CopierAlert::CloseFailed, &row.id);
        }
    }

    /// For how many milliseconds the broker has not confirmed the stop-loss of
    /// a position, or has not read whether a waiting entry was filled, if that
    /// is longer than the limit. A position that is being closed is for
    /// [`Self::check_close`], and stays unconfirmed until it is gone.
    fn unconfirmed(&mut self, id: &str, trade: &TradeStatus, now: u64) -> Option<u64> {
        let has_position = !trade.remaining.is_zero();
        // What was filled and is gone may only not be listed yet.
        let is_gone = trade.phase == TradePhase::Open && !trade.filled.is_zero();
        let confirmed = match trade.phase {
            TradePhase::Closing if has_position => return None,
            TradePhase::Open if has_position => trade.stop_confirmed_at_ms,
            TradePhase::Open | TradePhase::Closing if trade.entries_resting || is_gone => {
                trade.read_at_ms
            }
            TradePhase::Open | TradePhase::Closing | TradePhase::Closed => {
                self.unconfirmed_since.remove(id);
                return None;
            }
        };
        // Without a time the broker just started, or the trade is new.
        let since = match confirmed {
            Some(at) => at,
            None => self.unconfirmed_since.get(id).copied().unwrap_or(now),
        };
        let time = now.saturating_sub(since);
        let is_late = u128::from(time) > self.limits.unread.as_millis();
        if is_late || confirmed.is_none() {
            self.unconfirmed_since.insert(id.to_owned(), since);
        } else {
            self.unconfirmed_since.remove(id);
        }
        is_late.then_some(time)
    }

    /// One alert for all trades together, and one when all are confirmed again.
    /// Meanwhile another only for a trade that was still confirmed when the
    /// told ones no longer were. `late` is since when each is not confirmed, and
    /// `all_known` whether the broker told about every trade.
    fn tell_unconfirmed(&mut self, late: &[u64], all_known: bool, now: u64) {
        let (may_tell, told_until) = match self.unconfirmed_told {
            Some((at, until)) => (now.saturating_sub(at) >= UNCONFIRMED_AGAIN, until),
            None => (true, 0),
        };
        let untold = late.iter().copied().filter(|since| *since > told_until);
        if let Some(since) = untold.min().filter(|_| may_tell) {
            let minutes = now.saturating_sub(since) / 60_000;
            tracing::warn!(minutes, "copied trades are not confirmed");
            let last = late.iter().copied().max().unwrap_or(since);
            self.unconfirmed_told = Some((now, last + SAME_OUTAGE));
            // Not beside an older one that could not leave yet.
            self.due.retain(|alert| {
                !matches!(
                    alert,
                    CopierAlert::Unconfirmed(_) | CopierAlert::ConfirmedAgain
                )
            });
            self.due.insert(CopierAlert::Unconfirmed(minutes));
        } else if all_known
            && self.unconfirmed_since.is_empty()
            && self.unconfirmed_told.take().is_some()
            && !std::mem::take(&mut self.gone_since_told)
        {
            self.due.insert(CopierAlert::ConfirmedAgain);
        }
    }

    /// Cancel the resting entries of a trade whose channel was stopped. Its
    /// position, stop-loss and take-profits stay. The stop is confirmed only
    /// when the broker reports that none rests any more.
    async fn cancel(&mut self, row: &Dispatch) -> Result<(), ReadError> {
        let Some(stop) = self.stops.get_mut(&row.id).filter(|stop| !stop.recorded) else {
            return Ok(());
        };
        let signal = bounded(store::signal(&self.desk.db, &row.message_id)).await?;
        // The broker refuses one from before the trade.
        let now = OffsetDateTime::now_utc();
        let at = signal.map_or(now, |stored| stored.signal.posted_at.max(now));
        let target = MessageId::try_from(row.message_id.clone());
        let (Some(strategy), Ok(target)) = (strategy(&row.channel_id), target) else {
            return Ok(());
        };
        let environment = wire(row.environment);
        let broker = &self.desk.broker;
        let sent = broker.cancel_entries(strategy, environment, target, stop.id.clone(), ms(at));
        match sent.await {
            Ok(FollowupReply::Applied { .. } | FollowupReply::Duplicate) => stop.recorded = true,
            // It closed meanwhile; the next round sees that.
            Ok(FollowupReply::NoOpenTrade | FollowupReply::NotUnique) => {}
            Err(failure) => {
                if !stop.refused.contains(&failure) {
                    stop.refused.push(failure);
                    tracing::warn!(?failure, "the cancel after a stop was not taken");
                }
                if !is_passing(failure) {
                    self.tell(CopierAlert::StopUnconfirmed, &row.id);
                }
            }
        }
        Ok(())
    }

    /// Whether the approvals of the channels with an open trade still count.
    /// After the revocation of their device only follow-ups go on, and without
    /// a good approval nothing does.
    async fn check_approvals(&mut self) -> Result<(), ReadError> {
        let fresh = |at: Instant| at.elapsed() <= self.limits.compare;
        if self.approvals_checked.is_some_and(fresh) {
            return Ok(());
        }
        self.approvals_checked = Some(Instant::now());
        let db = self.desk.db.clone();
        let mut channels: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        for row in bounded(store::open_dispatches(&db, None)).await? {
            if row.is_followed() {
                let versions = channels.entry(row.channel_id).or_default();
                versions.insert(row.config_version);
            }
        }
        const ALERTS: [CopierAlert; 2] =
            [CopierAlert::ApprovalRevoked, CopierAlert::ApprovalInvalid];
        self.told
            .retain(|(alert, about)| !ALERTS.contains(alert) || channels.contains_key(about));
        for (channel, mut versions) in channels {
            let active = async { ApprovedConfig::load(&db, &channel).await.map(drop) };
            let mut checks = vec![bounded_check(active).await];
            if checks[0] == Err(Some(CopierAlert::ApprovalRevoked)) {
                // The reader needs it as well, to tell a new entry.
                let active = bounded(store::channel(&db, &channel)).await?;
                versions.extend(active.and_then(|channel| channel.active_version));
            }
            for version in versions {
                let exit = async { ExitConfig::load(&db, &channel, version).await.map(drop) };
                checks.push(bounded_check(exit).await);
            }
            // The last one is the worst, and says all of it.
            let mut worst = ALERTS.into_iter().rev();
            let worst = worst.find(|alert| checks.contains(&Err(Some(*alert))));
            for alert in ALERTS {
                if worst == Some(alert) {
                    self.tell(alert, &channel);
                } else if !checks.contains(&Err(None)) {
                    // Later it is news again.
                    self.told.remove(&(alert, channel.clone()));
                }
            }
        }
        Ok(())
    }

    /// Look at the broker's own list of trades, of both accounts.
    async fn compare(&mut self) -> Result<(), ReadError> {
        let asked = self.desk.copier.halt_asked.swap(0, Ordering::AcqRel);
        if asked > 0 {
            // Until the broker says otherwise, also when it says nothing.
            for since in &mut self.halting_since {
                since.get_or_insert_with(Instant::now);
            }
            self.halted = [asked > 1; 2];
            self.compared = None;
        }
        // Every round until the halt is finished or the owner knows.
        let limit = self.limits.unconfirmed + ROUND;
        let halting = self.halting_since.iter().flatten();
        let hurry = halting.clone().any(|since| since.elapsed() <= limit);
        let fresh = |at: Instant| at.elapsed() <= self.limits.compare;
        if !hurry && self.compared.is_some_and(fresh) {
            return Ok(());
        }
        self.compared = Some(Instant::now());
        let status = self.desk.broker.status().await.ok();
        let accounts = [
            (
                Environment::Simulation,
                status.as_ref().map(|s| &s.simulation),
            ),
            (
                Environment::Production,
                status.as_ref().map(|s| &s.production),
            ),
        ];
        for (index, (environment, reported)) in accounts.into_iter().enumerate() {
            self.check_halt(index, environment, reported);
        }
        if let Some(status) = &status {
            self.check_signers(status);
        }
        for (environment, reported) in accounts {
            if let Some(reported) = reported {
                self.check_reset(environment, reported);
                self.check_released(environment, reported);
                self.find_unknown(environment, reported).await?;
            }
        }
        Ok(())
    }

    /// After a halt no entry may rest for long, nor a position that has to be
    /// closed. Without an answer from the broker that is as unconfirmed as
    /// before.
    fn check_halt(
        &mut self,
        index: usize,
        environment: Environment,
        reported: Option<&EnvironmentStatus>,
    ) {
        let about = format!("{environment:?}");
        let since = &mut self.halting_since[index];
        if let Some(account) = reported {
            self.halted[index] = account.halted;
        }
        match reported {
            Some(account)
                if account.halted
                    && (account.flatten_pending
                        // Then it does not know what is open or rests.
                        || account.ledger_too_new
                        || open_trades(account).any(|t| t.entries_resting)) =>
            {
                since.get_or_insert_with(Instant::now);
            }
            Some(_) => {
                *since = None;
                for alert in [CopierAlert::HaltUnconfirmed, CopierAlert::HaltUnanswered] {
                    self.told.remove(&(alert, about.clone()));
                    // Unless it is also about the other account.
                    if !self.told.iter().any(|(told, _)| *told == alert) {
                        self.due.remove(&alert);
                        self.without_phones.remove(&alert);
                    }
                }
            }
            None => {}
        }
        if since.is_some_and(|at| at.elapsed() > self.limits.unconfirmed) {
            let alert = match self.halted[index] {
                true => CopierAlert::HaltUnconfirmed,
                false => CopierAlert::HaltUnanswered,
            };
            self.tell(alert, &about);
        }
    }

    /// The broker says it until the owner resumes, or until its next start.
    fn check_reset(&mut self, environment: Environment, reported: &EnvironmentStatus) {
        let about = format!("{environment:?}");
        if !reported.reset {
            // Later it is news again.
            self.told.remove(&(CopierAlert::StateReset, about));
        } else if reported.halted {
            self.tell(CopierAlert::StateReset, &about);
        }
    }

    /// The broker does not touch a trade that the owner ended, so only he can
    /// act on what shows up later. Told once for each trade, because the issue
    /// can come and go.
    fn check_released(&mut self, environment: Environment, reported: &EnvironmentStatus) {
        for trade in &reported.trades {
            if trade.issue == Some(TradeIssue::AppearedAfterRelease) {
                let about = format!("{environment:?} {}", trade.message_id.as_str());
                self.tell(CopierAlert::AppearedAfterRelease, &about);
            }
        }
    }

    /// The broker disabled or halted what a revoked device had signed, or it
    /// cannot check who signed. Before the first limits are signed the latter
    /// stops nothing.
    fn check_signers(&mut self, status: &StatusReply) {
        let accounts = [&status.simulation, &status.production];
        let signed = accounts.iter().any(|a| !a.strategies.is_empty());
        let has = |issue| status.issues.contains(&issue);
        for (alert, stands) in [
            (CopierAlert::SignerNotTrusted, has(Issue::SignerNotTrusted)),
            (
                CopierAlert::TrustedKeysMissing,
                has(Issue::TrustedKeysMissing) && signed,
            ),
        ] {
            if stands {
                self.tell(alert, "");
            } else {
                // Later it is news again.
                self.told.remove(&(alert, String::new()));
            }
        }
    }

    /// A trade that Core does not know means that something is wrong, whoever
    /// opened it.
    async fn find_unknown(
        &mut self,
        environment: Environment,
        reported: &EnvironmentStatus,
    ) -> Result<(), ReadError> {
        let ids = open_trades(reported).map(|trade| trade.message_id.as_str().to_owned());
        let ids: Vec<String> = ids.collect();
        for ids in ids.chunks(store::MAX_LIST) {
            let rows = bounded(store::dispatches(&self.desk.db, ids)).await?;
            for id in ids {
                let known = rows.iter().any(|row| {
                    row.message_id == *id && row.environment == environment && row.may_be_open()
                });
                if !known {
                    let about = format!("{environment:?} {id}");
                    self.tell(CopierAlert::UnknownTrade, &about);
                }
            }
        }
        Ok(())
    }
}

/// The alert that the refusal of an approval needs. `Err(None)`: the database
/// did not answer, which says nothing about it.
async fn bounded_check(
    load: impl Future<Output = Result<(), ApprovalError>>,
) -> Result<(), Option<CopierAlert>> {
    match timeout(LOAD_LIMIT, load).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(ApprovalError::Revoked)) => Err(Some(CopierAlert::ApprovalRevoked)),
        Ok(Err(error)) if !error.is_unavailable() => Err(Some(CopierAlert::ApprovalInvalid)),
        Ok(Err(_)) | Err(_) => Err(None),
    }
}

fn open_trades(account: &EnvironmentStatus) -> impl Iterator<Item = &TradeStatus> {
    let trades = account.trades.iter();
    trades.filter(|trade| trade.phase != TradePhase::Closed)
}

impl StopCancel {
    fn new() -> Result<Self, ReadError> {
        let id = format!("stop_{}", Uuid::new_v4().simple());
        Ok(Self {
            id: MessageId::try_from(id).map_err(|_| ReadError::Database("stop id".into()))?,
            since: Instant::now(),
            recorded: false,
            refused: Vec::new(),
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use serde_json::json;

    use super::*;

    pub(in crate::copier) fn desk() -> Desk {
        Desk {
            db: Database::init(),
            copier: Arc::new(Copier::new(crate::copier::ingest::IngestClient::new(
                "/nowhere", 0,
            ))),
            broker: Arc::new(BrokerClient::new("/nowhere", 0)),
            notifier: Notifier::default(),
        }
    }

    #[test]
    fn a_later_read_of_a_trade_is_no_change_of_its_row() {
        let trade = |times: Value| {
            let mut trade = json!({
                "strategy_id": "dc-11", "message_id": "1", "symbol": "XAUTUSDT", "side": "LONG",
                "phase": "open", "reconciling": false, "entries_resting": false,
                "protected": true, "filled": "1", "remaining": "1", "entry": "2450",
                "stop_loss": "2400", "moving_stop_to": null, "take_profits": [], "leverage": 5,
                "opened_at_ms": 1, "closed_at_ms": null, "realized_pnl": null, "issue": null,
            });
            trade["read_at_ms"] = times.clone();
            trade["stop_confirmed_at_ms"] = times;
            to_json(&serde_json::from_value(trade).unwrap()).unwrap()
        };
        assert_eq!(trade(json!(5)), trade(json!(6)));
        assert_eq!(trade(json!(5)), trade(Value::Null));
    }

    #[tokio::test]
    async fn a_trade_is_late_when_it_is_not_confirmed_for_too_long() {
        const MINUTE: u64 = 60_000;
        let trade = |phase: &str, remaining: &str, resting: bool, at: Value| -> TradeStatus {
            serde_json::from_value(json!({
                "strategy_id": "dc-11", "message_id": "1", "symbol": "XAUTUSDT", "side": "LONG",
                "phase": phase, "reconciling": false, "entries_resting": resting,
                "protected": true, "filled": remaining, "remaining": remaining, "entry": "2450",
                "stop_loss": "2400", "moving_stop_to": null, "take_profits": [], "leverage": 5,
                "opened_at_ms": 1, "closed_at_ms": null, "realized_pnl": null, "issue": null,
                // The other time never counts.
                "stop_confirmed_at_ms": if remaining == "0" { json!(null) } else { at.clone() },
                "read_at_ms": if remaining == "0" { at } else { json!(null) },
            }))
            .unwrap()
        };
        let none = Value::Null;
        let mut keeper = Keeper::new(desk(), Limits::default());
        let now = 100 * MINUTE;

        // A position, and an entry that may have been filled meanwhile.
        for (remaining, resting) in [("1", false), ("1", true), ("0", true)] {
            let open = |at: Value| trade("open", remaining, resting, at);
            let short = open(json!(now - 2 * MINUTE));
            assert_eq!(keeper.unconfirmed("a", &short, now), None);
            assert!(keeper.unconfirmed_since.is_empty());
            let long = open(json!(now - 3 * MINUTE));
            assert_eq!(keeper.unconfirmed("a", &long, now), Some(3 * MINUTE));
            // A restart of the broker confirms nothing.
            let restarted = open(none.clone());
            let later = now + MINUTE;
            let time = keeper.unconfirmed("a", &restarted, later);
            assert_eq!(time, Some(4 * MINUTE));
            // Nor does a close. The position itself is for `check_close`, but
            // not an entry that can still fill.
            let closing = trade("closing", remaining, resting, none.clone());
            let time = keeper.unconfirmed("a", &closing, later);
            assert_eq!(time, (remaining == "0").then_some(4 * MINUTE));
            assert!(!keeper.unconfirmed_since.is_empty());
            let good = open(json!(later));
            assert_eq!(keeper.unconfirmed("a", &good, later), None);
            assert!(keeper.unconfirmed_since.is_empty());
            // Without a time it counts from the first look.
            assert_eq!(keeper.unconfirmed("a", &restarted, now), None);
            let time = keeper.unconfirmed("a", &restarted, now + 2 * MINUTE);
            assert_eq!(time, None);
            let time = keeper.unconfirmed("a", &restarted, now + 3 * MINUTE);
            assert_eq!(time, Some(3 * MINUTE));
            let closed = trade("closed", "0", false, none.clone());
            assert_eq!(keeper.unconfirmed("a", &closed, now), None);
            assert!(keeper.unconfirmed_since.is_empty());
        }
        // While it is being closed, an entry that is read is no news, and one
        // that is not is.
        for (minutes, late) in [(2, None), (3, Some(3 * MINUTE))] {
            let closing = trade("closing", "0", true, json!(now - minutes * MINUTE));
            assert_eq!(keeper.unconfirmed("a", &closing, now), late);
        }
        // Nothing was filled, and nothing can be.
        for phase in ["open", "closing"] {
            let idle = trade(phase, "0", false, json!(1));
            assert_eq!(keeper.unconfirmed("a", &idle, now), None);
            assert!(keeper.unconfirmed_since.is_empty());
        }
    }

    #[tokio::test]
    async fn a_trade_that_was_not_told_is_told_later() {
        const SECOND: u64 = 1_000;
        const MINUTE: u64 = 60 * SECOND;
        let mut keeper = Keeper::new(desk(), Limits::default());
        // Since when the late trades are not confirmed, whether the broker told
        // about all, the time, and what is then told.
        let mut told = |late: &[u64], all_known: bool, now: u64| {
            keeper.unconfirmed_since = late.iter().map(|at| (at.to_string(), *at)).collect();
            keeper.tell_unconfirmed(late, all_known, now);
            std::mem::take(&mut keeper.due)
                .into_iter()
                .collect::<Vec<_>>()
        };
        let again = [CopierAlert::ConfirmedAgain];
        let start = 100 * MINUTE;

        // One outage is one alert, also for a trade that was read a little
        // later than the first, and however long it lasts.
        let (a, b) = (start, start + 30 * SECOND);
        let now = start + 2 * MINUTE + SECOND;
        assert_eq!(told(&[a], true, now), [CopierAlert::Unconfirmed(2)]);
        for minutes in [1, 10, 300] {
            assert_eq!(told(&[a, b], true, now + minutes * MINUTE), []);
        }
        // Another trade is told hours later, with its own time.
        let c = start + 300 * MINUTE;
        let now = c + 3 * MINUTE;
        assert_eq!(told(&[a, b, c], true, now), [CopierAlert::Unconfirmed(3)]);
        // But the next one not within 10 minutes of that.
        let d = now + MINUTE;
        for minutes in [4, 9] {
            assert_eq!(told(&[a, c, d], true, now + minutes * MINUTE), []);
        }
        let now = now + 10 * MINUTE;
        assert_eq!(told(&[a, c, d], true, now), [CopierAlert::Unconfirmed(9)]);
        // One that was confirmed in between counts as another.
        let b = now + 20 * MINUTE;
        let now = b + 3 * MINUTE;
        assert_eq!(told(&[a, b], true, now), [CopierAlert::Unconfirmed(3)]);

        // Only when the broker told about all, and once.
        assert_eq!(told(&[], false, now + MINUTE), []);
        assert_eq!(told(&[], true, now + MINUTE), again);
        assert_eq!(told(&[], true, now + 2 * MINUTE), []);
        // After that an outage is told at once, for all trades with the
        // longest time.
        let now = now + 9 * MINUTE;
        let late = [now - 3 * MINUTE, now - 7 * MINUTE];
        assert_eq!(told(&late, true, now), [CopierAlert::Unconfirmed(7)]);

        // One that could not leave makes room for the next.
        keeper.due.insert(CopierAlert::Unconfirmed(7));
        let now = now + 20 * MINUTE;
        keeper.tell_unconfirmed(&[now - 3 * MINUTE], true, now);
        let due: Vec<_> = keeper.due.iter().copied().collect();
        assert_eq!(due, [CopierAlert::Unconfirmed(3)]);
    }

    #[tokio::test]
    async fn an_alert_waits_until_the_owner_is_known() {
        // The database does not answer.
        assert_eq!(desk().alert(CopierAlert::OutcomeLost).await, None);

        // A halt goes out without the phones, and stays for them.
        let mut keeper = Keeper::new(desk(), Limits::default());
        keeper.due = [CopierAlert::OutcomeLost, CopierAlert::HaltUnanswered].into();
        for _ in 0..2 {
            keeper.send_due().await;
            assert_eq!(keeper.due.len(), 2);
            assert_eq!(keeper.without_phones, [CopierAlert::HaltUnanswered].into());
        }
    }

    #[tokio::test]
    async fn a_signer_that_is_not_trusted_is_told_once() {
        let status = |issue, signed: bool| -> StatusReply {
            let strategies = match signed {
                true => json!([{
                    "id": "dc-11", "enabled": true, "environment": "simulation",
                    "expires_at_ms": 1, "mandate_sha256": "", "disabled_reason": null,
                }]),
                false => json!([]),
            };
            let account = |strategies: Value| {
                json!({
                    "available": true, "credentials": true, "halted": false,
                    "flatten_pending": false, "halt_persisted": true, "reset": false,
                    "halt_sha256": "", "reconciled": true,
                    "account": {
                        "balance": null, "pnl_24h": "0", "pnl_7d": "0", "daily_used": "0",
                        "weekly_used": "0",
                    },
                    "strategies": strategies, "trades": [],
                })
            };
            serde_json::from_value(json!({
                "version": "1", "live_enabled": false, "issues": [issue],
                "simulation": account(strategies), "production": account(json!([])),
            }))
            .unwrap()
        };
        let mut keeper = Keeper::new(desk(), Limits::default());
        for (issue, alert) in [
            (Issue::SignerNotTrusted, CopierAlert::SignerNotTrusted),
            (Issue::TrustedKeysMissing, CopierAlert::TrustedKeysMissing),
        ] {
            for (issue, told) in [
                (issue, true),
                (issue, false),
                (Issue::StateReset, false),
                (issue, true),
            ] {
                keeper.check_signers(&status(issue, true));
                assert_eq!(keeper.due.remove(&alert), told);
            }
        }
        // Before the owner signed anything, no device is missed.
        keeper.told.clear();
        keeper.check_signers(&status(Issue::TrustedKeysMissing, false));
        assert!(keeper.due.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_halt_is_followed_until_nothing_of_it_is_left() {
        const HALT: CopierAlert = CopierAlert::HaltUnconfirmed;
        let account = |halted: bool, flatten_pending: bool, resting: bool| -> EnvironmentStatus {
            serde_json::from_value(json!({
                "available": true, "credentials": true, "halted": halted,
                "flatten_pending": flatten_pending, "halt_persisted": true, "reset": false,
                "halt_sha256": "", "reconciled": true,
                "account": {
                    "balance": null, "pnl_24h": "0", "pnl_7d": "0", "daily_used": "0",
                    "weekly_used": "0",
                },
                "strategies": [],
                "trades": [{
                    "strategy_id": "dc-11", "message_id": "1", "symbol": "XAUTUSDT",
                    "side": "LONG", "phase": "open", "reconciling": false,
                    "entries_resting": resting, "protected": true, "filled": "1",
                    "remaining": "1", "entry": "2450", "stop_loss": "2400",
                    "moving_stop_to": null, "take_profits": ["2500"], "leverage": 5,
                    "opened_at_ms": 1, "closed_at_ms": null, "realized_pnl": null, "issue": null,
                }],
            }))
            .unwrap()
        };
        let mut keeper = Keeper::new(desk(), Limits::default());
        // Of a trade that the owner ended, something shows up once.
        const APPEARED: CopierAlert = CopierAlert::AppearedAfterRelease;
        let mut released = account(true, false, false);
        for (environment, issue, told) in [
            (Environment::Simulation, None, false),
            (
                Environment::Simulation,
                Some(TradeIssue::AppearedAfterRelease),
                true,
            ),
            (Environment::Simulation, None, false),
            (
                Environment::Simulation,
                Some(TradeIssue::AppearedAfterRelease),
                false,
            ),
            (
                Environment::Production,
                Some(TradeIssue::AppearedAfterRelease),
                true,
            ),
        ] {
            (released.trades[0].phase, released.trades[0].issue) = (TradePhase::Closed, issue);
            keeper.check_released(environment, &released);
            assert_eq!(keeper.due.remove(&APPEARED), told);
        }

        // So is a reset of an account, until the broker reports none.
        for (environment, reset, halted, told) in [
            (Environment::Simulation, false, true, false),
            (Environment::Simulation, true, true, true),
            (Environment::Simulation, true, true, false),
            (Environment::Production, true, true, true),
            (Environment::Simulation, false, true, false),
            (Environment::Simulation, true, false, false),
            (Environment::Simulation, true, true, true),
        ] {
            let mut status = account(halted, false, false);
            status.reset = reset;
            keeper.check_reset(environment, &status);
            assert_eq!(keeper.due.remove(&CopierAlert::StateReset), told);
        }

        let soon = Duration::from_secs(100);
        let mut too_new = account(true, false, false);
        (too_new.ledger_too_new, too_new.trades) = (true, Vec::new());
        for (status, unfinished) in [
            (account(true, false, true), true),
            (account(true, true, false), true),
            (account(true, false, false), false),
            (account(false, true, true), false),
            (too_new, true),
        ] {
            keeper.check_halt(1, Environment::Production, Some(&status));
            tokio::time::advance(soon).await;
            keeper.check_halt(1, Environment::Production, Some(&status));
            assert!(keeper.due.is_empty());
            tokio::time::advance(soon).await;
            // Silence does not end it.
            keeper.check_halt(1, Environment::Production, None);
            assert_eq!(keeper.due.remove(&HALT), unfinished, "{status:?}");
            let done = account(true, false, false);
            keeper.check_halt(1, Environment::Production, Some(&done));
        }

        // Asked for, and the broker never answers.
        assert!(keeper.compare().await.is_ok());
        keeper.desk.copier.halt_asked(false);
        assert!(keeper.compare().await.is_ok());
        assert!(keeper.due.is_empty());
        tokio::time::advance(soon * 2).await;
        assert!(keeper.compare().await.is_ok());
        assert_eq!(keeper.due, [CopierAlert::HaltUnanswered].into());
        // The broker said it halted, and then nothing any more.
        keeper.due.clear();
        keeper.desk.copier.halt_asked(true);
        assert!(keeper.compare().await.is_ok());
        assert_eq!(keeper.due, [HALT].into());

        // Finished for one account, and then for the other.
        keeper.without_phones = [HALT].into();
        let done = account(true, false, false);
        keeper.check_halt(0, Environment::Simulation, Some(&done));
        assert_eq!(keeper.due, [HALT].into());
        keeper.check_halt(1, Environment::Production, Some(&done));
        assert!(keeper.due.is_empty() && keeper.without_phones.is_empty());
    }

    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000 + seconds).unwrap()
    }

    fn config() -> ApprovedConfig {
        let document = json!({
            "template": {
                "version": 1, "authors": ["31"],
                "instruments": {"XAUUSD": ["gold"], "BTCUSD": ["btc"]},
                "entry_patterns": ["(?P<side>buy) (?P<instrument>gold|btc) sl (?P<sl>[0-9]+) tp (?P<tp1>[0-9]+)"],
                "side_words": {"buy": ["buy"], "sell": ["sell"]},
                "followups": [], "decimal_separator": "."
            },
            "symbols": {
                "simulation": {"XAUUSD": "SXAUTUSDT"},
                "production": {"XAUUSD": "XAUTUSDT", "BTCUSD": "BTCUSDT"},
            },
        });
        ApprovedConfig::fixture(3, &document, at(0))
    }

    fn entry(instrument: &str) -> Entry {
        let intent = json!({
            "instrument": instrument, "side": "buy", "entry": "market",
            "sl": "2400", "tps": ["2500"],
        });
        Entry {
            message_id: "21".into(),
            channel_id: "11".into(),
            posted_at: at(100),
            edited_at: Some(at(130)),
            config_version: 3,
            intent: serde_json::from_value(intent).unwrap(),
        }
    }

    #[test]
    fn an_order_takes_an_approved_config_and_a_fresh_message() {
        let config = config();
        let gold = || entry("XAUUSD");
        let made = |entry: &Entry, now| {
            let made = open_request(&config, entry, Environment::Simulation, at(now));
            made.map(|request| request.message_id.as_str().to_owned())
        };
        let request = open_request(&config, &gold(), Environment::Simulation, at(200)).unwrap();
        assert_eq!(request.intent.instrument, "SXAUTUSDT");
        assert_eq!(request.strategy_id.as_str(), "dc-11");
        // An edit keeps the id and the age of the message.
        assert_eq!(request.message_id.as_str(), "21");
        assert_eq!(request.posted_at_ms, ms(at(100)));
        assert_eq!(request.edited_at_ms, Some(ms(at(130))));

        assert!(made(&gold(), 700).is_ok());
        assert_eq!(made(&gold(), 701), Err("too_old"));
        assert!(made(&gold(), 95).is_ok());
        assert_eq!(made(&gold(), 94), Err("from_the_future"));
        let early = Entry {
            posted_at: at(5),
            ..gold()
        };
        assert_eq!(made(&early, 10), Err("before_approval"));
        let other = Entry {
            config_version: 2,
            ..gold()
        };
        assert_eq!(made(&other, 200), Err("config_changed"));
        assert_eq!(made(&entry("BTCUSD"), 200), Err("no_contract"));
    }

    /// Also with a contract for it in an approved config.
    #[test]
    fn no_order_is_made_for_production() {
        for instrument in ["XAUUSD", "BTCUSD"] {
            let refused = open_request(
                &config(),
                &entry(instrument),
                Environment::Production,
                at(200),
            );
            assert_eq!(refused.unwrap_err(), "production_off");
        }
    }

    #[test]
    fn no_trade_is_proof_only_when_nothing_runs_and_the_ledger_goes_back_far_enough() {
        let reply = |running, since| TradeReply {
            trade: None,
            running,
            ledger_since_ms: since,
            followup_handled: false,
        };
        let sent = ms(at(0));
        assert_eq!(look(reply(true, 0), at(0)), Look::Running);
        assert_eq!(look(reply(false, sent - 1), at(0)), Look::NotOpened);
        assert_eq!(look(reply(false, sent), at(0)), Look::Lost);
        assert_eq!(look(reply(true, sent), at(0)), Look::Running);
    }

    #[test]
    fn broker_codes_fit_the_table() {
        use jarvis_copier_protocol::Reject;
        assert_eq!(code(Reject::SignalTooOld), "signal_too_old");
        assert_eq!(code(BrokerError::StrategyDisabled), "strategy_disabled");
        assert!(is_passing(BrokerFailure::Refused(BrokerError::Busy)));
        assert!(!is_passing(BrokerFailure::Refused(
            BrokerError::InvalidRequest
        )));
    }
}
