//! Sends the follow-ups the reader recorded, and tells the owner which were
//! not carried out. Simulation only: [`request`], the one place that makes
//! one, refuses production.
//!
//! The rows are the queue, so a restart changes nothing. One follow-up at a
//! time: none leaves while it is not known what became of another, also not for
//! another channel. The broker does one order sequence at a time for an account,
//! so the next one would only wait behind it, and it would keep one of the few
//! order slots. With one entry and one cancel at a time, a stop always finds a
//! slot.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::Ordering;

use jarvis_copier_protocol::{
    BrokerError, FollowupReply, FollowupRequest, Link, MessageId, SkipReason, Skipped, TradeIssue,
    TradePhase, TradeStatus,
};
use jarvis_signal_template::Action;
use time::OffsetDateTime;
use tokio::time::{timeout, Instant};

use super::broker::BrokerFailure;
use super::config::ExitConfig;
use super::reader::{bounded, caught, is_news, refused, ReadError};
use super::store::{self, Environment, Followup, OUTCOME_UNKNOWN, PENDING};
use super::worker::{
    code, is_passing, ms, strategy, Desk, Limits, LOAD_LIMIT, MAX_AGE, RETRY, ROUND, WRITE_LIMIT,
};
use crate::notify::{CopierAlert, FollowupAlert};

/// A close that is carried out later than this is told as a late one.
const LATE_CLOSE: time::Duration = time::Duration::seconds(120);
/// Most that wait. Above it only closing and cancelling still count.
const MAX_WAITING: usize = 32;

pub(super) struct Sender {
    desk: Desk,
    limits: Limits,
    /// When the next try of a row may be made.
    retry_at: HashMap<String, Instant>,
    /// Nothing is open but closes that keep failing.
    is_calm: bool,
}

/// What became of the entry of a follow-up.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    Open,
    /// Not known yet: a follow-up never overtakes its entry.
    Unknown,
    Ended(&'static str),
}

/// The only place that makes a follow-up. Everything in it is from the row,
/// so also after an edit or a restart it is what was recorded. Refuses with a
/// fixed code.
fn request(row: &Followup, now: OffsetDateTime) -> Result<FollowupRequest, &'static str> {
    let asked = &row.request;
    if asked.environment != Environment::Simulation {
        return Err("production_off");
    }
    if now - asked.posted_at > MAX_AGE && !is_close(row) {
        return Err(over(row));
    }
    let (Some(target), Some(id)) = (
        &asked.target_message_id,
        asked.id.strip_prefix("simulation:"),
    ) else {
        return Err("invalid_id");
    };
    Ok(FollowupRequest {
        strategy_id: strategy(&asked.channel_id).ok_or("invalid_id")?,
        environment: jarvis_copier_protocol::Environment::Simulation,
        message_id: MessageId::try_from(id.to_owned()).map_err(|_| "invalid_id")?,
        posted_at_ms: ms(asked.posted_at),
        target_message_id: MessageId::try_from(target.clone()).map_err(|_| "invalid_id")?,
        link: asked.link,
        actions: asked.actions.clone(),
    })
}

/// Why it ends when its time is over.
fn over(row: &Followup) -> &'static str {
    match row.t_first_sent {
        Some(_) => "gave_up",
        None => "late",
    }
}

/// Whether it closes the whole trade. The owner chose that this is never too
/// late: it is tried until the trade has ended.
fn is_close(row: &Followup) -> bool {
    row.request.actions.contains(&Action::CloseAll)
}

/// The broker has no key that works. A close waits for one.
fn waits_for_key(row: &Followup, error: BrokerError) -> bool {
    use BrokerError::{CredentialsMissing, CredentialsRefused};
    is_close(row) && matches!(error, CredentialsMissing | CredentialsRefused)
}

/// Whether it only takes risk away, which is worth trying for longer.
fn is_urgent(row: &Followup) -> bool {
    is_close(row) || row.request.actions.contains(&Action::Cancel)
}

/// How many minutes after its text was written a close left, if that is late.
fn late_close(row: &Followup) -> Option<i64> {
    let written = row.request.edited_at.unwrap_or(row.request.posted_at);
    let late = row.t_sent? - written;
    (is_close(row) && late > LATE_CLOSE).then(|| late.whole_minutes())
}

/// Whether the owner has to know that this was left out of an applied
/// follow-up: not when the trade closes, or has that stop already. A cancelled
/// entry always matters, also when what filled before that took the stop.
fn matters(left_out: &Skipped, trade: &TradeStatus) -> bool {
    match left_out.reason {
        SkipReason::EntryCancelled => true,
        SkipReason::ClosingAll => false,
        _ => left_out.action != Action::UpdateSl(trade.stop_loss),
    }
}

fn left_out_alert(left_out: &[Skipped]) -> Option<FollowupAlert> {
    let cancelled = |left: &Skipped| left.reason == SkipReason::EntryCancelled;
    if left_out.iter().any(cancelled) {
        return Some(FollowupAlert::EntryStopChanged);
    }
    (!left_out.is_empty()).then_some(FollowupAlert::LeftOut)
}

/// What the trade says went wrong with an action. WEEX can refuse one that the
/// broker took, which is not in the list of what it left out.
// ponytail: an issue from before this follow-up counts too, which is at worst
// one alert too many.
fn issue(trade: &TradeStatus) -> Option<String> {
    let issue = trade.issue?;
    matches!(
        issue,
        TradeIssue::PartialCloseFailed
            | TradeIssue::StopMoveFailed
            | TradeIssue::CloseFailed
            | TradeIssue::ForeignQuantity
            | TradeIssue::StopMissing
    )
    .then(|| code(issue))
}

impl Sender {
    pub fn new(desk: Desk, limits: Limits) -> Self {
        Self {
            desk,
            limits,
            retry_at: HashMap::new(),
            is_calm: true,
        }
    }

    pub async fn run(mut self) {
        let mut logged = None;
        loop {
            let sent = caught(self.round()).await;
            let told = caught(self.tell()).await;
            let more = match &sent {
                Ok(more) => *more,
                Err(_) => false,
            };
            match sent.and(told) {
                Ok(()) => logged = None,
                Err(error) if is_news(&mut logged, &error) => {
                    tracing::warn!(?error, "the copier cannot send follow-ups; trying again");
                }
                Err(_) => {}
            }
            if more {
                continue;
            }
            // The rows are asked for again in time, also without a wake-up.
            let pause = match self.is_calm {
                true => ROUND.min(self.limits.unconfirmed),
                false => RETRY,
            };
            let _ = timeout(pause, self.desk.copier.followups.notified()).await;
        }
    }

    /// Do one thing. Returns whether there may be more to do at once.
    async fn round(&mut self) -> Result<bool, ReadError> {
        let db = &self.desk.db.clone();
        let open = bounded(store::open_followups(db)).await?;
        let now = Instant::now();
        self.is_calm = open.iter().all(|row| self.is_slow(row));
        let old = std::mem::take(&mut self.retry_at);
        self.retry_at = open
            .iter()
            .map(|row| &row.request.id)
            .map(|id| (id.clone(), old.get(id).copied().unwrap_or(now)))
            .collect();

        let mut changed = false;
        for (row, reason) in self.to_end(&open) {
            changed |= bounded(store::skip_followup(db, &row.request.id, reason)).await?;
        }
        if changed {
            return Ok(true);
        }

        let mut unknown = false;
        for row in open.iter().filter(|row| row.result == OUTCOME_UNKNOWN) {
            match self.resolve(row).await? {
                true => changed = true,
                false => unknown = true,
            }
        }
        if unknown || changed {
            return Ok(!unknown);
        }

        let mut waiting: Vec<&Followup> = open.iter().collect();
        waiting.sort_by_key(|row| !is_urgent(row));
        let (mut held, mut first) = (BTreeSet::new(), Vec::new());
        for row in waiting {
            let Some(target) = &row.request.target_message_id else {
                continue;
            };
            // What is for one trade stays in order, after what closes or
            // cancels.
            if held.insert(target) {
                first.push((row, target));
            }
        }
        // A close that keeps failing does not hold up other trades.
        first.sort_by_key(|(row, _)| self.is_slow(row));
        for (row, target) in first {
            if self.retry_at[&row.request.id] > Instant::now() {
                continue;
            }
            match self.target(row, target).await? {
                // An edit that only waited to hear whether the entry opened.
                Target::Open if row.request.actions.is_empty() => {
                    let reason = "edit_not_followed";
                    bounded(store::skip_followup(db, &row.request.id, reason)).await?;
                    return Ok(true);
                }
                Target::Open => return self.attempt(row).await,
                Target::Unknown => {}
                Target::Ended(reason) => {
                    bounded(store::skip_followup(db, &row.request.id, reason)).await?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The rows that are not sent (again), and why.
    fn to_end<'a>(&self, open: &'a [Followup]) -> Vec<(&'a Followup, &'static str)> {
        let now = OffsetDateTime::now_utc();
        let is_over = |row: &Followup| {
            let tried = row.t_first_sent.is_some_and(|first| {
                let limit = self.limits.unconfirmed;
                !is_urgent(row) && now - first > limit
            });
            !is_close(row) && (tried || now - row.request.posted_at > MAX_AGE)
        };
        let (expired, open): (Vec<_>, Vec<_>) = open
            .iter()
            .filter(|row| row.reason.is_none())
            .partition(|row| is_over(row));
        let mut ended: Vec<_> = expired.into_iter().map(|row| (row, over(row))).collect();
        let waiting: Vec<_> = open
            .into_iter()
            .filter(|row| row.result == PENDING)
            .collect();
        let too_many = waiting.len().saturating_sub(MAX_WAITING);
        let small = waiting.into_iter().rev().filter(|row| !is_urgent(row));
        ended.extend(small.take(too_many).map(|row| (row, "queue_full")));
        ended
    }

    /// Find out what became of a follow-up that left. False while that can
    /// still change, or the broker does not say.
    async fn resolve(&mut self, row: &Followup) -> Result<bool, ReadError> {
        let (db, asked) = (&self.desk.db, &row.request);
        let (id, now) = (&asked.id, OffsetDateTime::now_utc());
        // The time does not matter: it is not sent here.
        let request = match request(row, asked.posted_at) {
            Ok(request) => request,
            Err(reason) => {
                let reason = Some(reason);
                bounded(store::settle_followup(db, id, "failed", reason, &[], now)).await?;
                return Ok(true);
            }
        };
        let (strategy, target) = (&request.strategy_id, &request.target_message_id);
        let (environment, own) = (request.environment, Some(&request.message_id));
        let broker = &self.desk.broker;
        let Ok(reply) = broker.trade(strategy, environment, target, own).await else {
            return Ok(false);
        };
        if reply.running {
            return Ok(false);
        }
        if reply.followup_handled {
            // What was left out of it is lost with the answer.
            let issue = reply.trade.as_ref().and_then(issue);
            let reason = issue.as_deref();
            bounded(store::settle_followup(db, id, "handled", reason, &[], now)).await?;
        } else if let (Some(_), Some(sent)) = (reply.trade, row.t_sent) {
            bounded(store::mark_followup_unsent(db, id, sent)).await?;
            self.retry_at.insert(id.clone(), self.next_try(row));
        } else {
            bounded(store::settle_followup(
                db,
                id,
                "outcome_lost",
                None,
                &[],
                now,
            ))
            .await?;
        }
        Ok(true)
    }

    async fn target(&self, row: &Followup, target: &String) -> Result<Target, ReadError> {
        let found = store::dispatches(&self.desk.db, std::slice::from_ref(target));
        let entry = bounded(found).await?.into_iter().find(|entry| {
            entry.environment == row.request.environment && entry.result != "skipped"
        });
        let Some(entry) = entry else {
            return Ok(Target::Ended("target_not_traded"));
        };
        Ok(match (entry.result.as_str(), &entry.trade) {
            (PENDING | OUTCOME_UNKNOWN, _) => Target::Unknown,
            ("gone_from_ledger", _) => Target::Ended("no_open_trade"),
            (_, None) => Target::Ended("target_not_traded"),
            (_, Some(trade)) => match serde_json::from_str::<TradeStatus>(trade) {
                Ok(trade) if trade.phase == TradePhase::Closed => Target::Ended("no_open_trade"),
                // The broker has the last word.
                _ => Target::Open,
            },
        })
    }

    /// Send it if it may still leave. Returns whether anything changed.
    async fn attempt(&mut self, row: &Followup) -> Result<bool, ReadError> {
        let (db, copier) = (&self.desk.db, &self.desk.copier);
        let id = &row.request.id;
        // As for an entry: nothing leaves while an approval changes.
        let Some(gate) = copier.gate.enter().await else {
            return Ok(false);
        };
        // An edit or a deletion may be on its way.
        if !copier.is_caught_up() {
            return Ok(false);
        }
        let asked = &row.request;
        let load = ExitConfig::load(db, &asked.channel_id, asked.config_version);
        let refusal = match timeout(LOAD_LIMIT, load).await {
            Ok(Ok(_)) => None,
            Ok(Err(error)) => {
                refused(error)?;
                Some("config_refused")
            }
            Err(_) => return Err(ReadError::Database("timeout".into())),
        };
        let now = OffsetDateTime::now_utc();
        let request = match refusal.map_or_else(|| request(row, now), Err) {
            Ok(request) => request,
            Err(reason) => {
                drop(gate);
                return bounded(store::skip_followup(db, id, reason)).await;
            }
        };
        match timeout(WRITE_LIMIT, store::mark_followup_sent(db, id, now)).await {
            Ok(Ok(true)) => {}
            // An edit or a deletion took its place, or is about to. What is
            // for another trade goes on.
            Ok(Ok(false)) => {
                self.retry_at.insert(id.clone(), self.next_try(row));
                return Ok(true);
            }
            // It may be written. Nothing was sent, which the broker confirms.
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => return Err(ReadError::Database("timeout".into())),
        }
        let handed_over = self.desk.broker.followup(&request).await;
        drop(gate);

        let reply = match handed_over {
            Ok(answer) => answer.wait().await,
            Err(failure) => Err(failure),
        };
        let mut left_out = Vec::new();
        let (result, reason) = match reply {
            Ok(FollowupReply::Applied { trade, skipped }) => {
                left_out = skipped;
                left_out.retain(|action| matters(action, &trade));
                ("applied", issue(&trade))
            }
            Ok(FollowupReply::Duplicate) => ("duplicate", None),
            Ok(FollowupReply::NoOpenTrade) => ("no_open_trade", None),
            Ok(FollowupReply::NotUnique) => ("not_unique", None),
            // It may have been carried out. The broker is asked before the
            // next try.
            Err(
                BrokerFailure::TimedOut
                | BrokerFailure::Unknown
                | BrokerFailure::Refused(BrokerError::StateUnavailable),
            ) => return Ok(true),
            Err(BrokerFailure::Refused(error))
                if !(is_passing(BrokerFailure::Refused(error)) || waits_for_key(row, error)) =>
            {
                ("failed", Some(code(error)))
            }
            Err(BrokerFailure::Unreachable | BrokerFailure::Refused(_)) => {
                self.retry_at.insert(id.clone(), self.next_try(row));
                bounded(store::mark_followup_unsent(db, id, now)).await?;
                return Ok(true);
            }
        };
        tracing::info!(result, ?reason, "the broker answered a follow-up");
        let (reason, now) = (reason.as_deref(), OffsetDateTime::now_utc());
        // When this fails the broker is asked what became of it.
        bounded(store::settle_followup(
            db, id, result, reason, &left_out, now,
        ))
        .await?;
        copier.attention.notify_one();
        Ok(true)
    }

    /// Tell the owner what was not carried out, once for each follow-up.
    async fn tell(&mut self) -> Result<(), ReadError> {
        let desk = self.desk.clone();
        let rows = bounded(store::untold_followups(&desk.db)).await?;
        let missed = desk.copier.missed.load(Ordering::Acquire);
        if rows.is_empty() && !missed {
            return Ok(());
        }
        let trades = bounded(store::open_dispatches(&desk.db, None)).await?;
        let channels: BTreeSet<&str> = trades
            .iter()
            .filter(|trade| trade.result != PENDING)
            .map(|trade| trade.channel_id.as_str())
            .collect();
        if missed {
            desk.copier.missed.store(false, Ordering::Release);
            let alert = CopierAlert::Followup(FollowupAlert::Missed);
            if !channels.is_empty() && desk.alert(alert).await != Some(true) {
                desk.copier.missed.store(true, Ordering::Release);
            }
        }

        let mut quiet = Vec::new();
        let mut alerts: BTreeMap<FollowupAlert, Vec<&Followup>> = BTreeMap::new();
        for row in &rows {
            let is_open = row.result == PENDING || row.result == OUTCOME_UNKNOWN;
            if is_open && !self.is_overdue(row) {
                continue;
            }
            let trade_open = channels.contains(row.request.channel_id.as_str());
            match self.alert_for(row, trade_open).await? {
                Some(alert) => alerts.entry(alert).or_default().push(row),
                None if is_open => {}
                None => quiet.push(row),
            }
        }
        bounded(store::mark_told(&desk.db, &quiet)).await?;
        for (alert, rows) in alerts {
            // Told again after a crash in between, never not at all.
            if desk.alert(CopierAlert::Followup(alert)).await == Some(true) {
                tracing::warn!(?alert, count = rows.len(), "follow-ups need the owner");
                bounded(store::mark_told(&desk.db, &rows)).await?;
            }
        }
        Ok(())
    }

    /// Whether it is a close that did not get through for a while.
    fn is_slow(&self, row: &Followup) -> bool {
        is_close(row) && self.is_overdue(row)
    }

    fn next_try(&self, row: &Followup) -> Instant {
        Instant::now() + if self.is_slow(row) { ROUND } else { RETRY }
    }

    fn is_overdue(&self, row: &Followup) -> bool {
        let since = row.t_first_sent.unwrap_or(row.t_added);
        OffsetDateTime::now_utc() - since > self.limits.unconfirmed
    }

    async fn alert_for(
        &self,
        row: &Followup,
        trade_open: bool,
    ) -> Result<Option<FollowupAlert>, ReadError> {
        use FollowupAlert as Alert;
        let reason = row.reason.as_deref().unwrap_or_default();
        // A change of an entry itself matters only for a trade of it.
        let cancels = row.request.actions.contains(&Action::Cancel);
        match (row.request.link, reason) {
            (Link::Edit, "target_not_traded") if cancels => return Ok(None),
            (Link::Edit, "target_not_traded") => return Ok(Some(Alert::EntryNotSent)),
            (Link::Delete, "target_not_traded") | (Link::Edit | Link::Delete, "no_open_trade") => {
                return Ok(None)
            }
            _ => {}
        }
        // Always told, unlike one in time.
        let late = match row.result.as_str() {
            "applied" | "handled" => late_close(row).map(|minutes| (minutes, reason.is_empty())),
            "failed" => late_close(row).map(|minutes| (minutes, false)),
            _ => None,
        };
        if let Some((minutes, done)) = late {
            return Ok(Some(match done {
                true => Alert::LateClose(minutes),
                false => Alert::LateCloseFailed(minutes),
            }));
        }
        Ok(match (row.result.as_str(), reason) {
            // The message itself took it back.
            (PENDING | OUTCOME_UNKNOWN | "skipped", "superseded" | "deleted") => None,
            (PENDING | OUTCOME_UNKNOWN, _) | ("outcome_lost", _) | ("skipped", "gave_up") => {
                Some(Alert::Unconfirmed)
            }
            ("applied" | "handled", issue) if !issue.is_empty() => Some(Alert::LeftOut),
            ("applied" | "handled", _)
                if cancels
                    && row.request.link == Link::Edit
                    && matches!(row.left_out.as_deref(), None | Some("[]")) =>
            {
                Some(Alert::EntryCancelled)
            }
            ("handled", _) => {
                // These are never left out.
                let sure = |action: &Action| matches!(action, Action::CloseAll | Action::Cancel);
                let all_sure = row.request.actions.iter().all(sure);
                (!all_sure).then_some(Alert::Unconfirmed)
            }
            ("applied", _) => {
                let left_out = row.left_out.as_deref().unwrap_or_default();
                match serde_json::from_str::<Vec<Skipped>>(left_out) {
                    Ok(left_out) => left_out_alert(&left_out),
                    Err(_) => Some(Alert::LeftOut),
                }
            }
            ("duplicate", _) | ("skipped", "already_sent") => {
                let texts = store::followups_of(&self.desk.db, &row.request.message_id);
                let differs = bounded(texts).await?.iter().any(|text| {
                    text.result != "skipped" && text.request.actions != row.request.actions
                });
                differs.then_some(Alert::EditIgnored)
            }
            ("not_unique", _) => Some(Alert::NotUnique),
            ("no_open_trade", _) => None,
            ("failed", _) => Some(Alert::Failed),
            // Never sent: that matters only while there is a trade.
            _ if !trade_open => None,
            (_, "late") => Some(Alert::Late),
            (_, "edited_entry") => Some(Alert::EditedEntry),
            (_, "edit_not_followed") => Some(Alert::EntryEdit),
            (_, "versions_disagree" | "not_read_by_trade") => Some(Alert::Versions),
            (_, "config_refused") => Some(Alert::SettingsRefused),
            (
                _,
                "gap"
                | "before_entry"
                | "no_earlier_signal"
                | "previous_unreadable"
                | "reply_not_a_signal"
                | "target_not_traded"
                | "no_open_trade",
            ) => Some(Alert::NoTrade),
            _ => Some(Alert::Failed),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copier::store::NewFollowup;

    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000 + seconds).unwrap()
    }

    fn row(id: &str, target: &str, actions: &[Action], posted_at: OffsetDateTime) -> Followup {
        Followup {
            request: NewFollowup {
                id: format!("simulation:{id}"),
                message_id: id.split('-').next().unwrap().into(),
                target_message_id: Some(target.into()),
                channel_id: "11".into(),
                environment: Environment::Simulation,
                link: Link::Reply,
                actions: actions.to_vec(),
                config_version: 1,
                posted_at,
                edited_at: None,
            },
            result: PENDING.into(),
            reason: None,
            left_out: None,
            t_added: posted_at,
            t_first_sent: None,
            t_sent: None,
        }
    }

    #[test]
    fn a_follow_up_is_made_from_its_row_for_simulation_and_in_time() {
        // A close of the whole trade has no such limit.
        let close = row("3", "1", &[Action::CloseAll], at(0));
        assert!(request(&close, at(90_000)).is_ok());
        let mut asked = row("2-e5", "1", &[Action::MoveSlToEntry], at(0));
        let made = request(&asked, at(600)).unwrap();
        assert_eq!(made.message_id.as_str(), "2-e5");
        assert_eq!(made.target_message_id.as_str(), "1");
        assert_eq!(made.strategy_id.as_str(), "dc-11");
        assert_eq!(made.posted_at_ms, 1_800_000_000_000);
        assert_eq!(made.actions, [Action::MoveSlToEntry]);
        assert_eq!(request(&asked, at(601)).err(), Some("late"));
        for error in [
            BrokerError::CredentialsMissing,
            BrokerError::CredentialsRefused,
        ] {
            assert!(waits_for_key(&close, error) && !waits_for_key(&asked, error));
        }
        assert!(!waits_for_key(&close, BrokerError::UnknownStrategy));
        asked.t_first_sent = Some(at(1));
        assert_eq!(request(&asked, at(601)).err(), Some("gave_up"));
        asked.request.target_message_id = None;
        assert_eq!(request(&asked, at(1)).err(), Some("invalid_id"));
        asked.request.environment = Environment::Production;
        assert_eq!(request(&asked, at(1)).err(), Some("production_off"));
    }

    #[test]
    fn what_waits_ends_in_time_and_never_makes_a_close_wait() {
        let sender = Sender::new(super::super::worker::tests::desk(), Limits::default());
        let ended = |rows: &[Followup]| -> Vec<(String, &'static str)> {
            let ended = sender.to_end(rows).into_iter();
            let mut ended: Vec<_> = ended
                .map(|(row, reason)| (row.request.message_id.clone(), reason))
                .collect();
            ended.sort();
            ended
        };
        let is = |id: &str, reason| (id.to_owned(), reason);
        let now = OffsetDateTime::now_utc();
        let ago = |seconds| now - time::Duration::seconds(seconds);
        let (mv, close) = (Action::MoveSlToEntry, Action::CloseAll);

        // Only closing and cancelling are tried for more than two minutes, and
        // only a close of the whole trade for more than ten.
        let mut tried = [
            row("1", "9", &[mv], ago(150)),
            row("2", "8", &[close], ago(150)),
            row("3", "7", &[Action::Cancel], ago(601)),
            row("4", "6", &[mv], ago(150)),
            row("5", "5", &[close], ago(90_000)),
            row("6", "4", &[Action::ClosePartial(99.into())], ago(601)),
        ];
        for row in &mut tried[..3] {
            row.t_first_sent = Some(row.t_added);
        }
        let too_late = [is("1", "gave_up"), is("3", "gave_up"), is("6", "late")];
        assert_eq!(ended(&tried), too_late);
        // One that is given up already is not given up again.
        tried[0].reason = Some("deleted".into());
        assert_eq!(ended(&tried), too_late[1..]);

        let mut rows: Vec<_> = (100..132)
            .map(|id| row(&id.to_string(), &id.to_string(), &[mv], now))
            .collect();
        assert_eq!(ended(&rows), []);
        rows.push(row("200", "200", &[close], now));
        assert_eq!(ended(&rows), [is("131", "queue_full")]);
        rows.push(row("201", "201", &[mv], now));
        assert_eq!(
            ended(&rows),
            [is("131", "queue_full"), is("201", "queue_full")]
        );
    }

    #[tokio::test]
    async fn a_cancel_that_was_left_out_is_not_told_as_done() {
        let sender = Sender::new(super::super::worker::tests::desk(), Limits::default());
        let mut edited = row("1-e5", "1", &[Action::Cancel], OffsetDateTime::now_utc());
        edited.request.link = Link::Edit;
        edited.result = "applied".into();
        for (left_out, alert) in [
            (None, FollowupAlert::EntryCancelled),
            (Some("[]"), FollowupAlert::EntryCancelled),
            (
                Some(r#"[{"action":"cancel","reason":"not_allowed_for_link"}]"#),
                FollowupAlert::LeftOut,
            ),
        ] {
            edited.left_out = left_out.map(Into::into);
            let told = sender.alert_for(&edited, true).await;
            assert_eq!(told.unwrap(), Some(alert));
        }
    }

    #[test]
    fn a_close_is_late_by_when_its_text_was_written() {
        let mut close = row("2", "1", &[Action::CloseAll], at(0));
        assert_eq!(late_close(&close), None);
        close.t_sent = Some(at(120));
        assert_eq!(late_close(&close), None);
        close.t_sent = Some(at(1859));
        assert_eq!(late_close(&close), Some(30));
        close.request.edited_at = Some(at(1800));
        assert_eq!(late_close(&close), None);
        close.request.edited_at = None;
        close.request.actions = vec![Action::MoveSlToEntry];
        assert_eq!(late_close(&close), None);
    }

    #[test]
    fn only_what_would_have_changed_something_matters() {
        let trade: TradeStatus = serde_json::from_value(serde_json::json!({
            "strategy_id": "dc-11", "message_id": "1", "symbol": "XAUTUSDT", "side": "LONG",
            "phase": "open", "reconciling": false, "entries_resting": false, "protected": true,
            "filled": "1", "remaining": "1", "entry": "2450", "stop_loss": "2400",
            "moving_stop_to": null, "take_profits": ["2500"], "leverage": 5, "opened_at_ms": 1,
            "closed_at_ms": null, "realized_pnl": null, "issue": null,
        }))
        .unwrap();
        let left_out = |action, reason| matters(&Skipped { action, reason }, &trade);
        let no_position = SkipReason::NoPosition;
        assert!(left_out(Action::MoveSlToEntry, no_position));
        assert!(left_out(Action::UpdateSl(2390.into()), no_position));
        assert!(!left_out(Action::UpdateSl(2400.into()), no_position));
        let cancelled = SkipReason::EntryCancelled;
        assert!(left_out(Action::UpdateSl(2400.into()), cancelled));
        assert!(!left_out(Action::MoveSlToEntry, SkipReason::ClosingAll));
    }

    #[test]
    fn a_cancelled_entry_has_its_own_text() {
        let left = |reason| Skipped {
            action: Action::UpdateSl(2390.into()),
            reason,
        };
        let (other, cancelled) = (
            left(SkipReason::NoPosition),
            left(SkipReason::EntryCancelled),
        );
        assert_eq!(left_out_alert(&[]), None);
        assert_eq!(left_out_alert(&[other]), Some(FollowupAlert::LeftOut));
        let changed = Some(FollowupAlert::EntryStopChanged);
        assert_eq!(left_out_alert(&[other, cancelled]), changed);
    }
}
