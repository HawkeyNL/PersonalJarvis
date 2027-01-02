//! Typed repository for the signal copier (schema 0028).
//!
//! Signals are written from the parser's typed [`Outcome`], never from message
//! text. A stored approval proves nothing by itself: the caller verifies the
//! signature before it writes one, and again whenever it loads a config. All
//! values are bound parameters; only constants are formatted into queries.

use jarvis_copier_protocol::{Link, Skipped};
use jarvis_signal_template::{Action, Intent, Outcome};
use jarvis_store::serde_bridge::{BindExt, CheckCause, TakeExt};
use jarvis_store::Database;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use surrealdb::types::RecordId;
use time::OffsetDateTime;
use uuid::Uuid;

use super::CLOCK_DIFFERENCE;

/// Most followed channels. The broker keeps at most 32 strategies and each
/// channel is one.
pub const MAX_CHANNELS: usize = 32;
/// Largest config JSON.
pub const MAX_CONFIG_BYTES: usize = 80 * 1024;
// ponytail: configs and approvals are never pruned, so this caps a channel at
// 500 x 80 KiB. Prune old inactive versions if a channel ever gets here.
pub const MAX_VERSIONS: usize = 500;
/// Most rows one list returns.
pub const MAX_LIST: usize = 200;
/// Messages that are neither signal-like nor a follow-up are kept this long.
pub const CHATTER_RETENTION_DAYS: u32 = 30;
/// Signals, follow-ups and dispatches are kept this long, and longer while a
/// trade is open or its outcome is not known.
pub const DISPATCH_RETENTION_DAYS: u32 = 365;
/// Rows deleted per statement and statements per sweep.
const PRUNE_BATCH: usize = 5_000;
const PRUNE_MAX_BATCHES: usize = 20;

#[derive(Debug)]
pub enum CopierStoreError {
    /// Only the kind: the message of a refused write can quote the value.
    Database(String),
    InvalidData,
    /// [`MAX_CHANNELS`] or [`MAX_VERSIONS`] is reached.
    Full,
    NotFound,
    /// The active config is no longer the one the owner saw, or another
    /// write got in first. Read again before a retry.
    Conflict,
    /// The approval was used before.
    Replayed,
}

impl std::fmt::Display for CopierStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(kind) => write!(f, "signal copier database error: {kind}"),
            Self::InvalidData => f.write_str("invalid signal copier row"),
            Self::Full => f.write_str("too many copier channels or config versions"),
            Self::NotFound => f.write_str("no such copier channel or config version"),
            Self::Conflict => f.write_str("copier channel changed"),
            Self::Replayed => f.write_str("copier approval already used"),
        }
    }
}

impl std::error::Error for CopierStoreError {}

impl CopierStoreError {
    /// It says nothing about the data: try again.
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Database(_) | Self::Conflict)
    }
}

impl From<surrealdb::Error> for CopierStoreError {
    fn from(error: surrealdb::Error) -> Self {
        // The fixed texts this module throws inside its transactions. Only a
        // thrown error counts: any other may quote stored data.
        if error.is_thrown() {
            let text = error.to_string();
            for (thrown, mapped) in [
                ("copier full", Self::Full),
                ("copier not found", Self::NotFound),
                ("copier conflict", Self::Conflict),
                ("copier replay", Self::Replayed),
            ] {
                if text.contains(thrown) {
                    return mapped;
                }
            }
        }
        if matches!(
            error.query_details(),
            Some(surrealdb::types::QueryError::TransactionConflict)
        ) {
            return Self::Conflict;
        }
        Self::Database(error.kind_str().to_owned())
    }
}

type Result<T> = std::result::Result<T, CopierStoreError>;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Channel {
    pub id: String,
    pub guild_id: String,
    pub name: String,
    /// The version that takes entries; `None` stops new entries.
    #[serde(default)]
    pub active_version: Option<u32>,
    #[serde(with = "time::serde::rfc3339")]
    pub changed_at: OffsetDateTime,
    pub changed_by: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    Owner,
    Jarvis,
}

/// A new, inactive config version. The first one adds the channel.
#[derive(Debug, Clone, Serialize)]
pub struct Draft {
    pub channel_id: String,
    pub guild_id: String,
    pub name: String,
    pub parent_version: Option<u32>,
    pub author: Author,
    /// The exact config JSON; the owner signs its SHA-256.
    pub config: String,
    pub changed_by: String,
}

/// A config version without its document.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Version {
    pub version: u32,
    #[serde(default)]
    pub parent_version: Option<u32>,
    pub author: Author,
    pub config_sha256: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Config {
    pub channel_id: String,
    pub version: u32,
    pub config: String,
    pub config_sha256: String,
}

/// An approval whose signature the caller verified.
#[derive(Debug, Clone, Serialize)]
pub struct Approval {
    pub request_id: Uuid,
    pub channel_id: String,
    pub version: u32,
    pub config_sha256: String,
    /// SHA-256 of the active config the owner saw, or of nothing.
    pub expected_state_sha256: String,
    /// The whole signed request as JSON.
    pub signed: String,
    pub changed_by: String,
}

/// The active config of one channel with the newest approval of exactly that
/// version. Not proof of anything until the caller has hashed
/// `config.config` again and verified `signed` against that hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveConfig {
    pub config: Config,
    pub approval: StoredApproval,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StoredApproval {
    /// The whole signed request as JSON.
    pub signed: String,
    #[serde(with = "time::serde::rfc3339")]
    pub approved_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    Entry,
    Followup,
    Skipped,
}

/// What Core made of one message. `O` is the parser's [`Outcome`] when
/// written and its JSON when read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signal<O> {
    /// The message id.
    pub id: String,
    pub channel_id: String,
    pub author_id: String,
    pub seq: u64,
    pub instance_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub posted_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub edited_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub received_at: OffsetDateTime,
    pub backfilled: bool,
    /// An entry, or a message that looked like one but was skipped.
    pub signal_like: bool,
    pub outcome: O,
    /// Fixed code.
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub target_message_id: Option<String>,
    pub config_version: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Environment {
    Simulation,
    Production,
}

/// A JSON text column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Json(pub Value);

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        serde_json::from_str(&text)
            .map(Self)
            .map_err(|_| serde::de::Error::custom("invalid JSON column"))
    }
}

/// A signal as stored, over all its edits (see [`record_signal`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StoredSignal {
    /// The kind of `signal.outcome`.
    pub kind: SignalKind,
    /// The newest edit's result, when it did not replace `signal.outcome`.
    #[serde(default)]
    pub edit_outcome: Option<Json>,
    /// Its fixed code, as [`Signal::reason`].
    #[serde(default)]
    pub edit_reason: Option<String>,
    #[serde(flatten)]
    pub signal: Signal<Json>,
}

/// One entry for the broker and its answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dispatch {
    /// `<environment>:<message id>`, with `-e<ms>` for an edit.
    pub id: String,
    pub message_id: String,
    pub channel_id: String,
    pub environment: Environment,
    /// Fixed codes.
    pub result: String,
    #[serde(default)]
    pub reason: Option<String>,
    /// The version that read this text. Follow-ups of the trade are read with
    /// it too.
    pub config_version: u32,
    /// The [`Intent`] of this text as JSON.
    pub intent: String,
    /// The broker's typed trade status as JSON.
    #[serde(default)]
    pub trade: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub t_sent: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub t_reply: Option<OffsetDateTime>,
}

/// Not sent. The entry may still leave.
pub const PENDING: &str = "pending";
/// Sent, or about to be, and the broker has not said what became of it.
pub const OUTCOME_UNKNOWN: &str = "outcome_unknown";

/// A dispatch to add.
#[derive(Debug, Clone, Serialize)]
pub struct NewDispatch {
    /// See [`Dispatch::id`].
    pub id: String,
    pub message_id: String,
    pub channel_id: String,
    pub environment: Environment,
    pub config_version: u32,
    pub intent: Intent,
    /// Of this text. `None` when it is not an edit.
    #[serde(with = "time::serde::rfc3339::option")]
    pub edited_at: Option<OffsetDateTime>,
}

/// A follow-up to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewFollowup {
    /// `<environment>:<message id>`, with `-e<ms>` for an edit and `-d` for
    /// the deletion of an entry.
    pub id: String,
    /// The message that asks for it: of an edited or deleted entry the entry.
    pub message_id: String,
    /// The entry of its trade. Without one it has to be added with a reason.
    #[serde(default)]
    pub target_message_id: Option<String>,
    pub channel_id: String,
    pub environment: Environment,
    pub link: Link,
    /// Exactly what the broker is asked, also after a restart.
    #[serde(with = "json_text")]
    pub actions: Vec<Action>,
    /// The version that read it.
    pub config_version: u32,
    #[serde(with = "time::serde::rfc3339")]
    pub posted_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub edited_at: Option<OffsetDateTime>,
}

/// A follow-up as stored. [`PENDING`] and [`OUTCOME_UNKNOWN`] mean what they
/// mean for a [`Dispatch`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Followup {
    #[serde(flatten)]
    pub request: NewFollowup,
    /// Fixed codes.
    pub result: String,
    #[serde(default)]
    pub reason: Option<String>,
    /// What the broker did not do, as JSON of [`Skipped`].
    #[serde(default)]
    pub left_out: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub t_added: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub t_first_sent: Option<OffsetDateTime>,
    /// The last attempt.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub t_sent: Option<OffsetDateTime>,
}

/// A value kept as JSON text.
mod json_text {
    use serde::de::{DeserializeOwned, Error as _};
    use serde::{ser::Error as _, Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(value: &T, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&serde_json::to_string(value).map_err(S::Error::custom)?)
    }

    pub fn deserialize<'de, T: DeserializeOwned, D: Deserializer<'de>>(
        from: D,
    ) -> Result<T, D::Error> {
        // Never quotes the text.
        serde_json::from_str(&String::deserialize(from)?)
            .map_err(|_| D::Error::custom("invalid JSON column"))
    }
}

/// How far a stop has got in one environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StopState {
    /// Sent without a known outcome: such an entry may still open a trade.
    pub entries_in_flight: usize,
    /// No entry order of the channel rests any more. Only the broker's own
    /// word counts for a trade that is open.
    pub resting_entries_cancelled: bool,
    /// The broker gave up on an order it could not find. Look on the exchange.
    pub order_unresolved: bool,
}

impl StopState {
    /// From [`open_dispatches`] of one channel. What is still pending does not
    /// count: after a stop it cannot leave.
    pub fn of(open: &[Dispatch], environment: Environment) -> Self {
        let mut state = Self {
            entries_in_flight: 0,
            resting_entries_cancelled: true,
            order_unresolved: false,
        };
        for row in open.iter().filter(|row| row.environment == environment) {
            state.entries_in_flight += usize::from(row.result == OUTCOME_UNKNOWN);
            state.resting_entries_cancelled &= !row.may_rest();
            state.order_unresolved |= row.trade_json()["issue"] == "order_unresolved";
        }
        state
    }
}

impl Dispatch {
    fn trade_json(&self) -> Value {
        let trade = self.trade.as_deref().unwrap_or_default();
        serde_json::from_str(trade).unwrap_or_default()
    }

    /// Whether an entry order of it may still fill. Of one of
    /// [`open_dispatches`] that was sent, only the broker can rule it out.
    pub fn may_rest(&self) -> bool {
        self.result != PENDING && self.trade_json()["entries_resting"] != false
    }

    /// Whether it left, and has not ended.
    pub fn is_followed(&self) -> bool {
        self.result != PENDING && self.may_be_open() && self.trade_json()["phase"] != "closed"
    }

    /// Whether it accounts for an open trade at the broker.
    pub fn may_be_open(&self) -> bool {
        match self.result.as_str() {
            PENDING | OUTCOME_UNKNOWN => true,
            "gone_from_ledger" => false,
            _ => self.trade.is_some(),
        }
    }
}

/// How far the ingest stream has been handled, and the last gap that concerns
/// every channel. The start of an ingest instance, also the first one, is such
/// a gap, with `seq` 0. Save a gap before handling what follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub instance_id: Uuid,
    pub seq: u64,
    pub last_gap_seq: u64,
    /// When Core saw that gap.
    #[serde(with = "time::serde::rfc3339")]
    pub last_gap_at: OffsetDateTime,
}

/// The last gap in one channel. When a channel is added to the ingest, also
/// again, Core has to save one itself: the ingest reports none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub instance_id: Uuid,
    pub seq: u64,
    /// When Core saw the gap, or when it surely ends.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

impl Cursor {
    /// The gap rule: whether nothing can be missing between `signal` and this
    /// position, given the last gap in its channel. `seq` restarts at 1 with
    /// every ingest start, so it only counts within one instance; the time
    /// catches a message that was posted before the gap but first seen, as an
    /// edit, after it.
    fn no_gap_since<O>(&self, signal: &Signal<O>, channel: Option<&Gap>) -> bool {
        let after = |seq, at| signal.seq > seq && signal.posted_at > at + CLOCK_DIFFERENCE;
        signal.instance_id == self.instance_id
            && after(self.last_gap_seq, self.last_gap_at)
            && channel.is_none_or(|gap| {
                let same = gap.instance_id == self.instance_id;
                after(if same { gap.seq } else { 0 }, gap.at)
            })
    }
}

const CHANNEL_FIELDS: &str =
    "record::id(id) AS id, guild_id, name, active_version, changed_at, changed_by";
const SIGNAL_FIELDS: &str = "record::id(id) AS id, channel_id, author_id, seq, instance_id, \
     posted_at, edited_at, received_at, backfilled, kind, signal_like, outcome, \
     edit_outcome, edit_reason, reason, target_message_id, config_version";
/// A dispatch that has not ended. `trade` is the broker's status as serde_json
/// writes it, without spaces. Anything else counts as open: that keeps more,
/// and a stop then waits for more.
const OPEN: &str = "result IN ['pending', 'outcome_unknown'] \
     OR (trade != NONE AND result != 'gone_from_ledger' \
       AND !string::contains(trade, '\"phase\":\"closed\"'))";
const DISPATCH_FIELDS: &str = "record::id(id) AS id, message_id, channel_id, environment, \
     result, reason, config_version, intent, trade, t_sent, t_reply";
const FOLLOWUP_FIELDS: &str = "record::id(id) AS id, message_id, target_message_id, channel_id, \
     environment, link, actions, config_version, posted_at, edited_at, result, reason, left_out, \
     t_added, t_first_sent, t_sent";

/// Run `query` with the record `$rid` and `bindings`, and check every
/// statement.
async fn run(
    db: &Database,
    query: &str,
    rid: RecordId,
    bindings: Value,
) -> Result<surrealdb::IndexedResults> {
    let query = db.query(query).bind_vars(bindings).bind_vars(("rid", rid));
    Ok(query.await?.check_cause()?)
}

async fn rows<T: DeserializeOwned>(db: &Database, query: &str, bindings: Value) -> Result<Vec<T>> {
    Ok(db
        .query(query)
        .bind_vars(bindings)
        .await?
        .check()?
        .take_serde(0)?)
}

async fn row<T: DeserializeOwned>(db: &Database, query: &str, rid: RecordId) -> Result<Option<T>> {
    let found: Vec<T> = run(db, query, rid, json!({})).await?.take_serde(0)?;
    Ok(found.into_iter().next())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Every channel, by name.
pub async fn channels(db: &Database) -> Result<Vec<Channel>> {
    rows(
        db,
        &format!(
            "SELECT {CHANNEL_FIELDS} FROM copier_channels ORDER BY name, id LIMIT {MAX_CHANNELS}"
        ),
        json!({}),
    )
    .await
}

pub async fn channel(db: &Database, id: &str) -> Result<Option<Channel>> {
    row(
        db,
        &format!("SELECT {CHANNEL_FIELDS} FROM $rid"),
        RecordId::new("copier_channels", id.to_owned()),
    )
    .await
}

/// Store a draft as the channel's next version and return its number. It
/// changes nothing until [`approve`] activates it: the row of a channel that
/// is active stays as it is. Two drafts at once conflict on the guard row, so
/// the limits hold.
pub async fn insert_version(db: &Database, draft: &Draft) -> Result<u32> {
    if draft.config.len() > MAX_CONFIG_BYTES {
        return Err(CopierStoreError::InvalidData);
    }
    let mut response = run(
        db,
        &format!(
            "BEGIN TRANSACTION; \
             UPSERT copier_guards:create SET touched_at = time::now() RETURN NONE; \
             IF array::len((SELECT VALUE id FROM copier_channels WHERE id != $rid \
               LIMIT {MAX_CHANNELS})) >= {MAX_CHANNELS} {{ THROW 'copier full'; }}; \
             LET $newest = (SELECT version FROM copier_configs WHERE channel_id = $d.channel_id \
               ORDER BY version DESC LIMIT 1)[0].version ?? 0; \
             IF $newest >= {MAX_VERSIONS} {{ THROW 'copier full'; }}; \
             IF (SELECT active_version FROM $rid)[0].active_version = NONE {{ \
               UPSERT $rid SET id = $d.channel_id, guild_id = $d.guild_id, name = $d.name, \
                 changed_at = time::now(), changed_by = $d.changed_by RETURN NONE; }}; \
             CREATE copier_configs SET id = $d.channel_id + ':' + <string>($newest + 1), \
               channel_id = $d.channel_id, version = $newest + 1, \
               parent_version = $d.parent_version, author = $d.author, config = $d.config, \
               config_sha256 = $sha, created_at = time::now() RETURN NONE; \
             SELECT version FROM copier_configs WHERE channel_id = $d.channel_id \
               ORDER BY version DESC LIMIT 1; \
             COMMIT TRANSACTION;"
        ),
        RecordId::new("copier_channels", draft.channel_id.clone()),
        json!({"d": draft, "sha": sha256_hex(draft.config.as_bytes())}),
    )
    .await?;
    let last = response
        .before_commit()
        .ok_or(CopierStoreError::InvalidData)?;
    let version: Option<u32> = response.take_serde((last, "version"))?;
    version.ok_or(CopierStoreError::InvalidData)
}

/// The newest versions of a channel, newest first, without the documents.
/// `active` is always one of them, however old it is: an approval names it.
pub async fn versions(
    db: &Database,
    channel_id: &str,
    active: Option<u32>,
    limit: usize,
) -> Result<Vec<Version>> {
    let mut versions: Vec<Version> = rows(
        db,
        &format!(
            "SELECT version, parent_version, author, config_sha256, created_at, \
             version = $active AS is_active FROM copier_configs WHERE channel_id = $channel \
             ORDER BY is_active DESC, version DESC LIMIT {limit}"
        ),
        json!({"channel": channel_id, "active": active}),
    )
    .await?;
    versions.sort_by_key(|version| std::cmp::Reverse(version.version));
    Ok(versions)
}

pub async fn config(db: &Database, channel_id: &str, version: u32) -> Result<Option<Config>> {
    row(
        db,
        "SELECT channel_id, version, config, config_sha256 FROM $rid",
        RecordId::new("copier_configs", format!("{channel_id}:{version}")),
    )
    .await
}

/// Record a verified approval and activate its version, in one transaction:
/// only while the active config is still the one the owner saw, and once per
/// request id. It is also a gap in the channel: the version before may have
/// read an author's last signal as nothing, so without a reply no follow-up is
/// linked past this moment.
pub async fn approve(db: &Database, approval: &Approval) -> Result<()> {
    db.query(
        "BEGIN TRANSACTION; \
         LET $channel = (SELECT active_version FROM $rid)[0]; \
         IF $channel = NONE { THROW 'copier not found'; }; \
         IF array::len((SELECT VALUE version FROM copier_approvals \
           WHERE record::id(id) = $a.request_id LIMIT 1)) > 0 \
           { THROW 'copier replay'; }; \
         LET $active = (SELECT config_sha256 FROM copier_configs \
           WHERE channel_id = $a.channel_id AND version = $channel.active_version \
           LIMIT 1)[0].config_sha256 ?? $no_state; \
         IF $active != $a.expected_state_sha256 { THROW 'copier conflict'; }; \
         LET $approved = (SELECT config_sha256 FROM copier_configs \
           WHERE channel_id = $a.channel_id AND version = $a.version \
           LIMIT 1)[0].config_sha256; \
         IF $approved = NONE OR $approved != $a.config_sha256 { THROW 'copier not found'; }; \
         CREATE copier_approvals SET id = $a.request_id, channel_id = $a.channel_id, \
           version = $a.version, config_sha256 = $a.config_sha256, signed = $a.signed, \
           approved_at = time::now() RETURN NONE; \
         UPDATE $rid SET active_version = $a.version, changed_at = time::now(), \
           changed_by = $a.changed_by RETURN NONE; \
         LET $gap = (SELECT instance_id, seq, at FROM $gap_rid)[0]; \
         LET $now = time::now(); \
         UPSERT $gap_rid SET id = $a.channel_id, \
           instance_id = $gap.instance_id ?? $no_instance, seq = $gap.seq ?? 0, \
           at = IF $gap != NONE AND $gap.at > $now THEN $gap.at ELSE $now END, \
           updated_at = $now RETURN NONE; \
         COMMIT TRANSACTION;",
    )
    .bind_vars(json!({
        "a": approval,
        "no_state": sha256_hex(b""),
        "no_instance": Uuid::nil(),
    }))
    .bind_vars((
        "rid",
        RecordId::new("copier_channels", approval.channel_id.clone()),
    ))
    .bind_vars((
        "gap_rid",
        RecordId::new("copier_gaps", approval.channel_id.clone()),
    ))
    .await?
    .check_cause()?;
    Ok(())
}

/// Stop new entries from a channel. Its versions and signals stay.
pub async fn deactivate(db: &Database, channel_id: &str, changed_by: &str) -> Result<()> {
    let updated: Vec<String> = run(
        db,
        "UPDATE $rid SET active_version = NONE, changed_at = time::now(), changed_by = $by \
         RETURN VALUE guild_id",
        RecordId::new("copier_channels", channel_id.to_owned()),
        json!({"by": changed_by}),
    )
    .await?
    .take_serde(0)?;
    if updated.is_empty() {
        return Err(CopierStoreError::NotFound);
    }
    Ok(())
}

/// The active config of a channel with its approval, or `None` when the
/// channel takes no entries. An active version whose document or approval is
/// missing is an error, never "no config". The caller must hash the config
/// again and verify the approval's signature before it uses either.
pub async fn active_config(db: &Database, channel_id: &str) -> Result<Option<ActiveConfig>> {
    let Some(version) = channel(db, channel_id)
        .await?
        .and_then(|channel| channel.active_version)
    else {
        return Ok(None);
    };
    let config = config(db, channel_id, version)
        .await?
        .ok_or(CopierStoreError::InvalidData)?;
    let approval = approvals(db, &config, 1)
        .await?
        .into_iter()
        .next()
        .ok_or(CopierStoreError::InvalidData)?;
    Ok(Some(ActiveConfig { config, approval }))
}

/// The approvals of exactly this version, newest first. As unproven as
/// [`ActiveConfig`].
pub async fn approvals(
    db: &Database,
    config: &Config,
    limit: usize,
) -> Result<Vec<StoredApproval>> {
    rows(
        db,
        "SELECT signed, approved_at FROM copier_approvals \
         WHERE channel_id = $channel AND version = $version AND config_sha256 = $sha \
         ORDER BY approved_at DESC LIMIT $limit",
        json!({
            "channel": config.channel_id,
            "version": config.version,
            "sha": config.config_sha256,
            "limit": limit.min(MAX_LIST),
        }),
    )
    .await
}

/// Store what became of a message. The first write fixes the row; the same
/// event again changes nothing, except that a live copy clears `backfilled`. A
/// newer edit
/// - keeps `seq` and `instance_id`, so it cannot pass the gap rule;
/// - never clears `signal_like`, so later follow-ups still see the message;
/// - replaces `outcome` only when that was no entry and the edit is one;
///   otherwise its result goes to `edit_outcome` and `edit_reason`.
///
/// So `outcome` is the first entry the message gave, not always the one that
/// was traded: take the details of a trade from its dispatch.
///
/// Two writes at once can end in [`CopierStoreError::Conflict`]: nothing was
/// stored then, so call it again.
pub async fn record_signal(db: &Database, signal: &Signal<Outcome>) -> Result<()> {
    let kind = match signal.outcome {
        Outcome::Entry(_) => SignalKind::Entry,
        Outcome::Followup { .. } => SignalKind::Followup,
        Outcome::Skipped(_) => SignalKind::Skipped,
    };
    let outcome =
        serde_json::to_string(&signal.outcome).map_err(|_| CopierStoreError::InvalidData)?;
    run(
        db,
        "BEGIN TRANSACTION; \
         LET $old = (SELECT kind, edited_at, backfilled FROM $rid)[0]; \
         LET $edited = IF $s.edited_at = NONE THEN NONE ELSE <datetime>$s.edited_at END; \
         IF $old = NONE { \
           CREATE $rid SET id = $s.id, channel_id = $s.channel_id, author_id = $s.author_id, \
             seq = $s.seq, instance_id = $s.instance_id, posted_at = <datetime>$s.posted_at, \
             edited_at = $edited, received_at = <datetime>$s.received_at, \
             backfilled = $s.backfilled, kind = $kind, \
             signal_like = $s.signal_like OR $kind = 'entry', \
             outcome = $outcome, reason = $s.reason, \
             target_message_id = $s.target_message_id, config_version = $s.config_version \
             RETURN NONE; \
         } ELSE IF $edited != NONE AND ($old.edited_at = NONE OR $edited > $old.edited_at) { \
           IF $kind = 'entry' AND $old.kind != 'entry' { \
             UPDATE $rid SET edited_at = $edited, kind = $kind, signal_like = true, \
               outcome = $outcome, edit_outcome = NONE, edit_reason = NONE, reason = $s.reason, \
               target_message_id = NONE, config_version = $s.config_version RETURN NONE; \
           } ELSE { \
             UPDATE $rid SET edited_at = $edited, edit_outcome = $outcome, \
               edit_reason = $s.reason, \
               signal_like = signal_like OR $s.signal_like RETURN NONE; \
           }; \
         } ELSE IF $edited = $old.edited_at AND $old.backfilled AND !$s.backfilled { \
           UPDATE $rid SET backfilled = false RETURN NONE; \
         }; \
         COMMIT TRANSACTION;",
        RecordId::new("copier_signals", signal.id.clone()),
        json!({"s": signal, "kind": kind, "outcome": outcome}),
    )
    .await?;
    Ok(())
}

pub async fn signal(db: &Database, message_id: &str) -> Result<Option<StoredSignal>> {
    row(
        db,
        &format!("SELECT {SIGNAL_FIELDS} FROM $rid"),
        RecordId::new("copier_signals", message_id.to_owned()),
    )
    .await
}

/// What a follow-up without a reply may belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviousSignal {
    Found(Box<StoredSignal>),
    None,
    /// There is one, but something may be missing since it was posted.
    Gap,
}

/// The same author's last signal-like message in the channel before `at`. It
/// counts only when the stored cursor is of the same ingest instance, with the
/// last gap of all channels and that of this one before the message; without a
/// cursor nothing counts. An older
/// message is never the answer instead. An edit never removes one. The caller
/// decides whether it may be the target of a follow-up.
pub async fn previous_signal_like(
    db: &Database,
    channel_id: &str,
    author_id: &str,
    at: OffsetDateTime,
) -> Result<PreviousSignal> {
    let found: Vec<StoredSignal> = rows(
        db,
        &format!(
            "SELECT {SIGNAL_FIELDS} FROM copier_signals \
             WHERE channel_id = $channel AND author_id = $author \
             AND posted_at < <datetime>$at AND signal_like = true \
             ORDER BY posted_at DESC LIMIT 1"
        ),
        json!({"channel": channel_id, "author": author_id, "at": rfc3339(at)?}),
    )
    .await?;
    let Some(previous) = found.into_iter().next() else {
        return Ok(PreviousSignal::None);
    };
    let gap = channel_gap(db, channel_id).await?;
    Ok(match cursor(db).await? {
        Some(cursor) if cursor.no_gap_since(&previous.signal, gap.as_ref()) => {
            PreviousSignal::Found(Box::new(previous))
        }
        _ => PreviousSignal::Gap,
    })
}

/// Signals posted before `before`, newest first, at most [`MAX_LIST`].
pub async fn signals(
    db: &Database,
    before: OffsetDateTime,
    limit: usize,
) -> Result<Vec<StoredSignal>> {
    rows(
        db,
        &format!(
            "SELECT {SIGNAL_FIELDS} FROM copier_signals WHERE posted_at < <datetime>$before \
             ORDER BY posted_at DESC, id DESC LIMIT $limit"
        ),
        json!({"before": rfc3339(before)?, "limit": limit.min(MAX_LIST)}),
    )
    .await
}

/// Add the row of an entry that is about to be queued, as [`PENDING`]. Returns
/// whether the row is pending, so whether the entry may be queued. Record the
/// signal first. As with [`record_signal`], [`CopierStoreError::Conflict`]
/// means nothing was stored: call it again.
///
/// A new row replaces what is still pending of an earlier text of the message.
/// None is added when an earlier text was sent: a message opens at most one
/// trade. That text is then not sent again, see [`mark_unsent`].
///
/// A text older than the one the signal has is never new work, as when the
/// edited text was fetched first and the live copy of the first text comes
/// after that. It is not queued, and nothing changes.
///
/// None is added either once this message was edited into a cancel, or once
/// another message followed this one up, sent or not:
/// it was given up then, and an edit must not bring it back. Nor when the
/// message was sent as a follow-up itself. This and [`add_followup`] rely on
/// the one reader that calls both, one message after the other.
pub async fn add_entry(db: &Database, entry: &NewDispatch) -> Result<bool> {
    let intent = serde_json::to_string(&entry.intent).map_err(|_| CopierStoreError::InvalidData)?;
    let mut response = db
        .query(
            "BEGIN TRANSACTION; \
             LET $known = (SELECT result FROM $rid)[0].result; \
             LET $edited = IF $d.edited_at = NONE THEN NONE ELSE <datetime>$d.edited_at END; \
             LET $latest = (SELECT edited_at FROM $signal)[0].edited_at; \
             LET $old = $latest != NONE AND ($edited = NONE OR $edited < $latest); \
             IF $known = NONE AND !$old { \
               UPDATE copier_dispatches SET result = 'skipped', reason = 'superseded', \
                 updated_at = time::now() WHERE message_id = $d.message_id \
                 AND environment = $d.environment AND result = 'pending' RETURN NONE; \
               UPDATE copier_dispatches SET reason = 'superseded', updated_at = time::now() \
                 WHERE message_id = $d.message_id AND environment = $d.environment \
                 AND result = 'outcome_unknown' RETURN NONE; \
               IF array::len((SELECT VALUE result FROM copier_dispatches \
                 WHERE message_id = $d.message_id AND environment = $d.environment \
                 AND result != 'skipped' LIMIT 1)) = 0 \
                 AND array::len((SELECT VALUE result FROM copier_followups \
                 WHERE ((link != 'edit' AND (target_message_id = $d.message_id \
                     OR (message_id = $d.message_id AND result != 'skipped'))) \
                   OR (message_id = $d.message_id AND string::contains(actions, $cancel) \
                     AND (link = 'edit' OR reason = 'edited_entry'))) \
                 AND environment = $d.environment LIMIT 1)) = 0 { \
                 CREATE $rid SET id = $d.id, message_id = $d.message_id, \
                   channel_id = $d.channel_id, environment = $d.environment, \
                   config_version = $d.config_version, intent = $intent, \
                   edited_at = $edited, \
                   result = 'pending', t_sent = time::now(), updated_at = time::now() \
                   RETURN NONE; \
                 UPDATE $signal SET dispatched = true RETURN NONE; \
               }; \
             }; \
             SELECT result FROM $rid WHERE !$old; \
             COMMIT TRANSACTION;",
        )
        .bind_vars(json!({"d": entry, "intent": intent, "cancel": "\"cancel\""}))
        .bind_vars(("rid", RecordId::new("copier_dispatches", entry.id.clone())))
        .bind_vars((
            "signal",
            RecordId::new("copier_signals", entry.message_id.clone()),
        ))
        .await?
        .check_cause()?;
    let last = response
        .before_commit()
        .ok_or(CopierStoreError::InvalidData)?;
    let result: Option<String> = response.take_serde((last, "result"))?;
    Ok(result.as_deref() == Some(PENDING))
}

/// Change one dispatch, only while `state` holds. Returns whether it did.
async fn change(db: &Database, id: &str, set: &str, state: &str, bindings: Value) -> Result<bool> {
    change_in(db, "copier_dispatches", id, set, state, bindings).await
}

async fn change_in(
    db: &Database,
    table: &str,
    id: &str,
    set: &str,
    state: &str,
    bindings: Value,
) -> Result<bool> {
    let changed: Vec<String> = run(
        db,
        &format!(
            "UPDATE $rid SET {set}, updated_at = time::now() WHERE {state} RETURN VALUE message_id"
        ),
        RecordId::new(table, id.to_owned()),
        bindings,
    )
    .await?
    .take_serde(0)?;
    Ok(!changed.is_empty())
}

/// The last step before an entry leaves: from here on its outcome is unknown,
/// also after a crash. Not while the signal has a newer text. When this returns
/// false nothing may be sent.
pub async fn mark_sent(db: &Database, id: &str, at: OffsetDateTime) -> Result<bool> {
    change(
        db,
        id,
        "result = 'outcome_unknown', t_sent = <datetime>$at",
        "result = 'pending' \
         AND type::record('copier_signals', message_id).edited_at IN [NONE, edited_at]",
        json!({"at": rfc3339(at)?}),
    )
    .await
}

/// The attempt is known to have ended without a trade, so the entry may be
/// sent again, unless it was given up meanwhile. `sent` names the attempt:
/// what is known about one says nothing about a later one.
pub async fn mark_unsent(db: &Database, id: &str, sent: OffsetDateTime) -> Result<bool> {
    change(
        db,
        id,
        "result = IF reason = NONE THEN 'pending' ELSE 'skipped' END",
        "result = 'outcome_unknown' AND t_sent = <datetime>$sent",
        json!({"sent": rfc3339(sent)?}),
    )
    .await
}

/// Give up an entry that did not leave.
pub async fn skip(db: &Database, id: &str, reason: &str) -> Result<bool> {
    change(
        db,
        id,
        "result = 'skipped', reason = $reason",
        "result = 'pending'",
        json!({"reason": reason}),
    )
    .await
}

/// Which entries that did not leave.
#[derive(Debug, Clone, Copy)]
pub enum Waiting<'a> {
    Message(&'a str),
    Channel(&'a str),
    /// Added, or last tried, before this.
    Before(OffsetDateTime),
    All,
}

/// Give up entries that did not leave. One that is on its way may still open,
/// but is not sent again.
pub async fn skip_waiting(db: &Database, which: Waiting<'_>, reason: &str) -> Result<()> {
    let (condition, value) = match which {
        Waiting::Message(id) => ("message_id = $value", json!(id)),
        Waiting::Channel(id) => ("channel_id = $value", json!(id)),
        Waiting::Before(at) => ("t_sent < <datetime>$value", json!(rfc3339(at)?)),
        Waiting::All => ("true", Value::Null),
    };
    rows::<Value>(
        db,
        &format!(
            "UPDATE copier_dispatches SET result = 'skipped', reason = $reason, \
             updated_at = time::now() WHERE result = 'pending' AND {condition} RETURN NONE; \
             UPDATE copier_dispatches SET reason = $reason, updated_at = time::now() \
             WHERE result = 'outcome_unknown' AND {condition} RETURN NONE"
        ),
        json!({"value": value, "reason": reason}),
    )
    .await?;
    Ok(())
}

/// What became of an entry that left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled<'a> {
    /// Fixed codes.
    pub result: &'a str,
    pub reason: Option<&'a str>,
    /// The broker's typed trade status as JSON.
    pub trade: Option<&'a str>,
}

/// The first outcome counts: a later one never replaces it.
pub async fn settle(
    db: &Database,
    id: &str,
    settled: &Settled<'_>,
    at: OffsetDateTime,
) -> Result<bool> {
    change(
        db,
        id,
        "result = $result, reason = $reason, trade = $trade, t_reply = <datetime>$at",
        "result = 'outcome_unknown'",
        json!({
            "result": settled.result, "reason": settled.reason, "trade": settled.trade,
            "at": rfc3339(at)?,
        }),
    )
    .await
}

/// A dispatch whose trade may be updated with what was asked at `$asked`: not
/// with an answer older than what it holds.
const UPDATABLE: &str = "trade != NONE AND result != 'gone_from_ledger' \
     AND (t_reply = NONE OR t_reply <= <datetime>$asked)";

/// A newer status of a trade for which nothing runs at the broker any more;
/// one that can still change must not confirm a stop. `asked` is from before
/// the question.
pub async fn update_trade(
    db: &Database,
    id: &str,
    trade: &str,
    asked: OffsetDateTime,
) -> Result<bool> {
    change(
        db,
        id,
        "trade = $trade, t_reply = time::now()",
        UPDATABLE,
        json!({"trade": trade, "asked": rfc3339(asked)?}),
    )
    .await
}

/// The broker has no such trade any more, and nothing runs for it.
pub async fn mark_gone(db: &Database, id: &str, asked: OffsetDateTime) -> Result<bool> {
    change(
        db,
        id,
        "result = 'gone_from_ledger', t_reply = time::now()",
        UPDATABLE,
        json!({"asked": rfc3339(asked)?}),
    )
    .await
}

/// The dispatches that have not ended, oldest first: still to be sent, without
/// a known outcome, or with a trade that is not closed.
pub async fn open_dispatches(db: &Database, channel_id: Option<&str>) -> Result<Vec<Dispatch>> {
    rows(
        db,
        &format!(
            "SELECT {DISPATCH_FIELDS} FROM copier_dispatches \
             WHERE ({OPEN}) AND ($all OR channel_id = $channel) ORDER BY t_sent, id"
        ),
        json!({"all": channel_id.is_none(), "channel": channel_id}),
    )
    .await
}

/// The dispatches of these messages, at most [`MAX_LIST`] messages.
pub async fn dispatches(db: &Database, message_ids: &[String]) -> Result<Vec<Dispatch>> {
    if message_ids.len() > MAX_LIST {
        return Err(CopierStoreError::InvalidData);
    }
    // ponytail: ten rows a message on average (two environments, edits, a
    // delete); the newest win if a list ever has more.
    rows(
        db,
        &format!(
            "SELECT {DISPATCH_FIELDS} FROM copier_dispatches WHERE message_id IN $ids \
             ORDER BY t_sent DESC, id LIMIT {}",
            MAX_LIST * 10
        ),
        json!({"ids": message_ids}),
    )
    .await
}

/// Add a follow-up and return its row; one that is known already stays as it
/// is. Only one that was `late` waits after all when it is added again without
/// a reason: then its live copy came after the one that was fetched. With a
/// `reason` it is stored as skipped and never sent. So is a text older than the
/// one the signal has, as `superseded`, and nothing else changes then. Record
/// the signal first, and call it again after a [`CopierStoreError::Conflict`].
///
/// For a message of its own (a reply, or about the last signal)
/// - its entry is given up when it did not leave, also when this follow-up is
///   not sent. One that is on its way is not sent again;
/// - it takes the place of a change of the entry that it was before;
/// - an edit takes the place of a text without a known outcome, which is not
///   sent again. If the broker did handle that text, it answers `duplicate` to
///   the edit. After a known outcome the edit is skipped as `already_sent`.
///
/// An edit of the entry takes the place of an earlier edit of it likewise.
pub async fn add_followup(
    db: &Database,
    followup: &NewFollowup,
    reason: Option<&str>,
) -> Result<Followup> {
    let mut response = db
        .query(format!(
            "BEGIN TRANSACTION; \
             LET $row = (SELECT result, reason, t_sent FROM $rid)[0]; \
             LET $edited = IF $f.edited_at = NONE THEN NONE ELSE <datetime>$f.edited_at END; \
             LET $latest = (SELECT edited_at FROM $signal)[0].edited_at; \
             LET $own = $f.link IN ['reply', 'last_signal']; \
             LET $old = $f.link != 'delete' AND $latest != NONE \
               AND ($edited = NONE OR $edited < $latest); \
             LET $sent = $own AND array::len((SELECT VALUE result FROM copier_followups \
               WHERE message_id = $f.message_id AND environment = $f.environment \
               AND result NOT IN ['pending', 'outcome_unknown', 'skipped'] LIMIT 1)) > 0; \
             LET $why = IF $old THEN 'superseded' \
               ELSE $reason ?? (IF $sent THEN 'already_sent' ELSE NONE END) END; \
             LET $revived = $row != NONE AND $why = NONE AND $row.result = 'skipped' \
               AND $row.reason = 'late' AND $row.t_sent = NONE; \
             IF $revived OR ($row = NONE AND !$old) {{ \
               UPDATE copier_followups SET result = 'skipped', reason = 'superseded', \
                 updated_at = time::now() WHERE message_id = $f.message_id \
                 AND environment = $f.environment AND result = 'pending' \
                 AND (link = $f.link OR ($own AND link IN ['reply', 'last_signal', 'edit'])) \
                 RETURN NONE; \
               UPDATE copier_followups SET reason = 'superseded', updated_at = time::now() \
                 WHERE message_id = $f.message_id AND environment = $f.environment \
                 AND result = 'outcome_unknown' \
                 AND (link = $f.link OR ($own AND link IN ['reply', 'last_signal', 'edit'])) \
                 RETURN NONE; \
             }}; \
             IF $revived {{ \
               UPDATE $rid SET result = 'pending', reason = NONE, notified_at = NONE, \
                 updated_at = time::now() RETURN NONE; \
             }} ELSE IF $row = NONE {{ \
               IF $own AND !$old {{ \
                 UPDATE copier_dispatches SET result = 'skipped', reason = 'followed_up', \
                   updated_at = time::now() WHERE message_id = $f.target_message_id \
                   AND environment = $f.environment AND result = 'pending' RETURN NONE; \
                 UPDATE copier_dispatches SET reason = 'followed_up', updated_at = time::now() \
                   WHERE message_id = $f.target_message_id AND environment = $f.environment \
                   AND result = 'outcome_unknown' RETURN NONE; \
               }}; \
               CREATE $rid SET id = $f.id, message_id = $f.message_id, \
                 target_message_id = $f.target_message_id, channel_id = $f.channel_id, \
                 environment = $f.environment, link = $f.link, actions = $f.actions, \
                 config_version = $f.config_version, \
                 result = IF $why = NONE THEN 'pending' ELSE 'skipped' END, reason = $why, \
                 posted_at = <datetime>$f.posted_at, edited_at = $edited, \
                 t_added = time::now(), updated_at = time::now() RETURN NONE; \
               UPDATE $signal SET dispatched = true RETURN NONE; \
             }}; \
             SELECT {FOLLOWUP_FIELDS} FROM $rid; \
             COMMIT TRANSACTION;"
        ))
        .bind_vars(json!({"f": followup, "reason": reason}))
        .bind_vars((
            "rid",
            RecordId::new("copier_followups", followup.id.clone()),
        ))
        .bind_vars((
            "signal",
            RecordId::new("copier_signals", followup.message_id.clone()),
        ))
        .await?
        .check_cause()?;
    let last = response
        .before_commit()
        .ok_or(CopierStoreError::InvalidData)?;
    let rows: Vec<Followup> = response.take_serde(last)?;
    rows.into_iter().next().ok_or(CopierStoreError::InvalidData)
}

/// The entry that the message, as a follow-up of its own, was last kept for.
pub async fn followup_target(db: &Database, message_id: &str) -> Result<Option<String>> {
    let found: Vec<String> = rows(
        db,
        "SELECT VALUE target_message_id FROM (SELECT target_message_id, t_added \
         FROM copier_followups WHERE message_id = $id AND link IN ['reply', 'last_signal'] \
         AND target_message_id != NONE \
         ORDER BY t_added DESC LIMIT 1)",
        json!({"id": message_id}),
    )
    .await?;
    Ok(found.into_iter().next())
}

/// The last step before a follow-up leaves. Also for a repeat, whatever became
/// of the attempt before it: the broker carries out an id once. Not once it was
/// given up, nor while the signal has a newer text. When this returns false
/// nothing may be sent.
pub async fn mark_followup_sent(db: &Database, id: &str, at: OffsetDateTime) -> Result<bool> {
    change_in(
        db,
        "copier_followups",
        id,
        "result = 'outcome_unknown', t_sent = <datetime>$at, \
         t_first_sent = t_first_sent ?? <datetime>$at",
        "result IN ['pending', 'outcome_unknown'] AND reason = NONE AND target_message_id != NONE \
         AND (link = 'delete' OR type::record('copier_signals', message_id).edited_at \
           IN [NONE, edited_at])",
        json!({"at": rfc3339(at)?}),
    )
    .await
}

/// The attempt surely did nothing. As [`mark_unsent`] for an entry. Only for
/// the first attempt: an earlier one may have been carried out.
pub async fn mark_followup_unsent(db: &Database, id: &str, sent: OffsetDateTime) -> Result<bool> {
    change_in(
        db,
        "copier_followups",
        id,
        "result = IF reason = NONE THEN 'pending' ELSE 'skipped' END",
        "result = 'outcome_unknown' AND t_sent = <datetime>$sent",
        json!({"sent": rfc3339(sent)?}),
    )
    .await
}

/// Give up what did not leave of a message, as after its deletion. One on its
/// way may still be carried out. One that was `late` is not for a live copy any
/// more. The deletion of an entry itself stays: nothing comes after it, and it
/// can be read twice.
pub async fn skip_followups(db: &Database, message_id: &str, reason: &str) -> Result<()> {
    rows::<Value>(
        db,
        "UPDATE copier_followups SET result = 'skipped', reason = $reason, \
         updated_at = time::now() WHERE message_id = $id AND link != 'delete' \
         AND (result = 'pending' OR (result = 'skipped' AND reason = 'late')) RETURN NONE; \
         UPDATE copier_followups SET reason = $reason, updated_at = time::now() \
         WHERE result = 'outcome_unknown' AND message_id = $id AND link != 'delete' RETURN NONE",
        json!({"id": message_id, "reason": reason}),
    )
    .await?;
    Ok(())
}

/// Give up one follow-up. One on its way is not sent again.
pub async fn skip_followup(db: &Database, id: &str, reason: &str) -> Result<bool> {
    change_in(
        db,
        "copier_followups",
        id,
        "result = IF result = 'pending' THEN 'skipped' ELSE result END, reason = $reason",
        "result IN ['pending', 'outcome_unknown'] AND reason = NONE",
        json!({"reason": reason}),
    )
    .await
}

/// A list of what was left out that does not fit its column.
pub const LEFT_OUT_TOO_LONG: &str = "left_out_too_long";
const MAX_LEFT_OUT: usize = 2048;

/// What became of a follow-up that left. The first outcome counts. One that
/// never left is skipped, with the reason.
///
/// The owner may have heard already that it was not confirmed. That it was
/// handled adds nothing then, but for what is always told: a late close, and
/// the cancel of an edited entry.
pub async fn settle_followup(
    db: &Database,
    id: &str,
    result: &str,
    reason: Option<&str>,
    left_out: &[Skipped],
    at: OffsetDateTime,
) -> Result<bool> {
    let left_out = serde_json::to_string(left_out).map_err(|_| CopierStoreError::InvalidData)?;
    // It must never keep the row open.
    let (left_out, reason) = match left_out.len() {
        0..=MAX_LEFT_OUT => (Some(left_out), reason),
        _ => (None, Some(LEFT_OUT_TOO_LONG)),
    };
    change_in(
        db,
        "copier_followups",
        id,
        "result = $result, reason = $reason, left_out = $left_out, t_reply = <datetime>$at, \
         notified_at = IF $result = 'handled' AND $reason = NONE \
           AND !string::contains(actions, '\"close_all\"') \
           AND !(link = 'edit' AND string::contains(actions, '\"cancel\"')) \
           THEN notified_at ELSE NONE END",
        "result = 'outcome_unknown'",
        json!({"result": result, "reason": reason, "left_out": left_out, "at": rfc3339(at)?}),
    )
    .await
}

/// The follow-ups without an outcome, in the order they came in.
pub async fn open_followups(db: &Database) -> Result<Vec<Followup>> {
    rows(
        db,
        &format!(
            "SELECT {FOLLOWUP_FIELDS} FROM copier_followups \
             WHERE result IN ['pending', 'outcome_unknown'] ORDER BY t_added, id"
        ),
        json!({}),
    )
    .await
}

/// Every version of a message as a follow-up.
pub async fn followups_of(db: &Database, message_id: &str) -> Result<Vec<Followup>> {
    rows(
        db,
        &format!(
            "SELECT {FOLLOWUP_FIELDS} FROM copier_followups WHERE message_id = $id \
             ORDER BY t_added, id"
        ),
        json!({"id": message_id}),
    )
    .await
}

/// The follow-ups that changed in the last day and that the owner was not told
/// about, at most [`MAX_LIST`].
pub async fn untold_followups(db: &Database) -> Result<Vec<Followup>> {
    rows(
        db,
        &format!(
            "SELECT {FOLLOWUP_FIELDS} FROM copier_followups \
             WHERE updated_at > time::now() - 1d AND notified_at = NONE \
             ORDER BY t_added, id LIMIT {MAX_LIST}"
        ),
        json!({}),
    )
    .await
}

/// The owner was told of these follow-ups, or needs not to be. Only while each
/// is still what it was then.
pub async fn mark_told(db: &Database, followups: &[&Followup]) -> Result<()> {
    for row in followups {
        change_in(
            db,
            "copier_followups",
            &row.request.id,
            "notified_at = time::now()",
            "result = $result AND reason = $reason",
            json!({"result": row.result, "reason": row.reason}),
        )
        .await?;
    }
    Ok(())
}

pub async fn cursor(db: &Database) -> Result<Option<Cursor>> {
    row(
        db,
        "SELECT instance_id, seq, last_gap_seq, last_gap_at FROM $rid",
        RecordId::new("copier_cursor", "ingest".to_owned()),
    )
    .await
}

/// The last gap of all channels together. An approval counts as one too.
pub async fn last_gap_at(db: &Database) -> Result<Option<OffsetDateTime>> {
    let gaps: Vec<Gap> = rows(
        db,
        "SELECT instance_id, seq, at FROM copier_gaps ORDER BY at DESC LIMIT 1",
        json!({}),
    )
    .await?;
    let all = cursor(db).await?.map(|cursor| cursor.last_gap_at);
    Ok(all.max(gaps.first().map(|gap| gap.at)))
}

/// Expects one reader of the ingest stream: the last write wins, and nothing
/// stops an older position from replacing a newer one.
pub async fn save_cursor(db: &Database, cursor: &Cursor) -> Result<()> {
    run(
        db,
        "UPSERT $rid SET id = 'ingest', instance_id = $c.instance_id, seq = $c.seq, \
         last_gap_seq = $c.last_gap_seq, \
         last_gap_at = <datetime>$c.last_gap_at, updated_at = time::now() RETURN NONE",
        RecordId::new("copier_cursor", "ingest".to_owned()),
        json!({"c": cursor}),
    )
    .await?;
    Ok(())
}

async fn channel_gap(db: &Database, channel_id: &str) -> Result<Option<Gap>> {
    row(
        db,
        "SELECT instance_id, seq, at FROM $rid",
        RecordId::new("copier_gaps", channel_id.to_owned()),
    )
    .await
}

/// Save a gap in one channel; one that concerns every channel goes in the
/// [`Cursor`]. Its time never moves back: a gap with a margin, for a channel
/// being added, can be followed by one without.
pub async fn save_gap(db: &Database, channel_id: &str, gap: &Gap) -> Result<()> {
    run(
        db,
        "BEGIN TRANSACTION; \
         LET $new = <datetime>$g.at; \
         LET $old = (SELECT at FROM $rid)[0].at ?? $new; \
         UPSERT $rid SET id = $channel, instance_id = $g.instance_id, seq = $g.seq, \
           at = IF $old > $new THEN $old ELSE $new END, updated_at = time::now() RETURN NONE; \
         COMMIT TRANSACTION;",
        RecordId::new("copier_gaps", channel_id.to_owned()),
        json!({"g": gap, "channel": channel_id}),
    )
    .await?;
    Ok(())
}

/// Delete chatter after [`CHATTER_RETENTION_DAYS`] and the rest after
/// [`DISPATCH_RETENTION_DAYS`], in bounded batches. Nothing of a message goes
/// while a dispatch of it has no known outcome or a trade that is not closed,
/// and no follow-up while that holds for its entry.
/// Channels, configs and approvals are never pruned.
pub async fn prune(db: &Database) -> Result<usize> {
    let mut total = 0;
    for (table, expired) in [
        (
            "copier_signals",
            format!(
                "dispatched = false AND signal_like = false AND kind = 'skipped' \
                 AND posted_at < time::now() - {CHATTER_RETENTION_DAYS}d"
            ),
        ),
        (
            "copier_signals",
            format!(
                "posted_at < time::now() - {DISPATCH_RETENTION_DAYS}d \
                 AND record::id(id) NOT IN $open"
            ),
        ),
        (
            "copier_dispatches",
            format!(
                "t_sent < time::now() - {DISPATCH_RETENTION_DAYS}d AND message_id NOT IN $open"
            ),
        ),
        (
            "copier_followups",
            format!(
                "t_added < time::now() - {DISPATCH_RETENTION_DAYS}d \
                 AND target_message_id NOT IN $open"
            ),
        ),
    ] {
        let query = format!(
            "LET $open = (SELECT VALUE message_id FROM copier_dispatches WHERE {OPEN}); \
             LET $ids = (SELECT VALUE id FROM {table} WHERE {expired} LIMIT {PRUNE_BATCH}); \
             DELETE $ids RETURN NONE; RETURN array::len($ids);"
        );
        for _ in 0..PRUNE_MAX_BATCHES {
            let deleted: Option<usize> = db.query(query.as_str()).await?.check()?.take_serde(3)?;
            let deleted = deleted.unwrap_or(0);
            total += deleted;
            if deleted < PRUNE_BATCH {
                break;
            }
        }
    }
    Ok(total)
}

fn rfc3339(at: OffsetDateTime) -> Result<String> {
    at.format(&time::format_description::well_known::Rfc3339)
        .map_err(|_| CopierStoreError::InvalidData)
}

#[cfg(test)]
mod tests {
    use std::env;

    use jarvis_signal_template::{EntryPrice, Intent, Side, SkipReason};
    use surrealdb::{engine::remote::ws::Ws, opt::auth::Root, Surreal};
    use time::Duration;

    use super::*;
    use jarvis_copier_protocol::{SkipReason as LeftOut, TradeIssue, TradePhase, TradeStatus};
    use rust_decimal::Decimal;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    async fn database() -> std::result::Result<Database, Box<dyn std::error::Error>> {
        let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
        db.signin(Root {
            username: env::var("JARVIS_SURREAL_TEST_USER")?,
            password: env::var("JARVIS_SURREAL_TEST_PASS")?,
        })
        .await?;
        jarvis_store::testing::use_scratch(
            &db,
            format!("copier_{}", Uuid::now_v7().simple()),
            "core",
        )
        .await?;
        jarvis_store::apply_baseline_schema(&db).await?;
        Ok(db)
    }

    fn draft(channel: &str, config: &str) -> Draft {
        Draft {
            channel_id: channel.into(),
            guild_id: "1".into(),
            name: "Signals".into(),
            parent_version: None,
            author: Author::Owner,
            config: config.into(),
            changed_by: "owner".into(),
        }
    }

    fn approval(version: u32, config: &str, seen: &str) -> Approval {
        Approval {
            request_id: Uuid::now_v7(),
            channel_id: "11".into(),
            version,
            config_sha256: sha256_hex(config.as_bytes()),
            expected_state_sha256: sha256_hex(seen.as_bytes()),
            signed: format!("{{\"v\":{version}}}"),
            changed_by: "device".into(),
        }
    }

    fn entry_outcome(sl: i64) -> Outcome {
        Outcome::Entry(Intent {
            instrument: "XAUUSD".into(),
            side: Side::Buy,
            entry: EntryPrice::Market,
            sl: sl.into(),
            tps: vec![],
        })
    }

    fn json_of(outcome: &Outcome) -> Json {
        Json(serde_json::to_value(outcome).unwrap())
    }

    /// The row as read back after one write.
    fn stored(signal: &Signal<Outcome>, kind: SignalKind) -> StoredSignal {
        let mut row = serde_json::to_value(signal).unwrap();
        row["outcome"] = json_of(&signal.outcome).0.to_string().into();
        row["kind"] = serde_json::to_value(kind).unwrap();
        serde_json::from_value(row).unwrap()
    }

    fn signal_row(id: &str, posted_at: OffsetDateTime) -> Signal<Outcome> {
        Signal {
            id: id.into(),
            channel_id: "11".into(),
            author_id: "31".into(),
            seq: 7,
            instance_id: Uuid::from_bytes([5; 16]),
            posted_at,
            edited_at: None,
            received_at: posted_at,
            backfilled: false,
            signal_like: true,
            outcome: entry_outcome(2400),
            reason: None,
            target_message_id: None,
            config_version: 1,
        }
    }

    /// What the broker sends, so the stored text is as it will be.
    fn trade_status(phase: TradePhase) -> TradeStatus {
        serde_json::from_value(json!({
            "strategy_id": "dc-11", "message_id": "1", "symbol": "XAUTUSDT", "side": "LONG",
            "phase": phase, "reconciling": false, "entries_resting": false, "protected": true,
            "filled": "1", "remaining": "1", "entry": "2450", "stop_loss": "2400",
            "moving_stop_to": null, "take_profits": ["2500"], "leverage": 5, "opened_at_ms": 1,
            "closed_at_ms": null, "realized_pnl": null, "issue": null,
        }))
        .unwrap()
    }

    fn intent() -> Intent {
        match entry_outcome(2400) {
            Outcome::Entry(intent) => intent,
            _ => unreachable!(),
        }
    }

    fn reply(id: &str, target: &str, now: OffsetDateTime) -> NewFollowup {
        NewFollowup {
            id: format!("simulation:{id}"),
            message_id: id.split('-').next().unwrap_or(id).into(),
            target_message_id: Some(target.into()),
            channel_id: "11".into(),
            environment: Environment::Simulation,
            link: Link::Reply,
            actions: vec![
                Action::ClosePartial(Decimal::from(50)),
                Action::MoveSlToEntry,
            ],
            config_version: 3,
            posted_at: now,
            edited_at: None,
        }
    }

    /// A row in any state.
    async fn record_dispatch(db: &Database, dispatch: &Dispatch) -> Result<()> {
        db.query(
            "BEGIN TRANSACTION; \
             UPSERT $rid SET id = $d.id, message_id = $d.message_id, channel_id = $d.channel_id, \
               environment = $d.environment, result = $d.result, reason = $d.reason, \
               config_version = $d.config_version, intent = $d.intent, \
               trade = $d.trade, t_sent = <datetime>$d.t_sent, \
               t_reply = IF $d.t_reply = NONE THEN NONE ELSE <datetime>$d.t_reply END, \
               updated_at = time::now() RETURN NONE; \
             UPDATE $signal SET dispatched = true RETURN NONE; \
             COMMIT TRANSACTION;",
        )
        .bind_vars(json!({"d": dispatch}))
        .bind_vars((
            "rid",
            RecordId::new("copier_dispatches", dispatch.id.clone()),
        ))
        .bind_vars((
            "signal",
            RecordId::new("copier_signals", dispatch.message_id.clone()),
        ))
        .await?
        .check_cause()?;
        Ok(())
    }

    fn dispatch_row(id: &str, message_id: &str, t_sent: OffsetDateTime) -> Dispatch {
        Dispatch {
            id: id.into(),
            message_id: message_id.into(),
            channel_id: "11".into(),
            environment: Environment::Simulation,
            result: "timeout".into(),
            reason: None,
            config_version: 1,
            intent: "{}".into(),
            trade: None,
            t_sent,
            t_reply: None,
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn only_a_matching_unused_approval_activates_a_version() -> TestResult {
        let db = database().await?;
        assert_eq!(channel(&db, "11").await?, None);
        assert_eq!(insert_version(&db, &draft("11", "{}")).await?, 1);
        let second = Draft {
            parent_version: Some(1),
            author: Author::Jarvis,
            ..draft("11", "[2]")
        };
        assert_eq!(insert_version(&db, &second).await?, 2);
        let listed = versions(&db, "11", None, MAX_VERSIONS).await?;
        assert_eq!(
            listed
                .iter()
                .map(|v| (v.version, v.parent_version, v.author))
                .collect::<Vec<_>>(),
            [(2, Some(1), Author::Jarvis), (1, None, Author::Owner)]
        );
        // Drafts activate nothing.
        assert_eq!(active_config(&db, "11").await?, None);

        let first = approval(1, "{}", "");
        for (bad, conflict) in [
            (approval(1, "{}", "[2]"), true),
            (approval(1, "[2]", ""), false),
            (approval(3, "{}", ""), false),
            (
                Approval {
                    channel_id: "12".into(),
                    ..approval(1, "{}", "")
                },
                false,
            ),
        ] {
            let error = approve(&db, &bad).await.unwrap_err();
            match error {
                CopierStoreError::Conflict => assert!(conflict, "{bad:?}"),
                CopierStoreError::NotFound => assert!(!conflict, "{bad:?}"),
                other => panic!("{bad:?}: {other:?}"),
            }
        }
        assert_eq!(active_config(&db, "11").await?, None);
        approve(&db, &first).await?;
        let active = active_config(&db, "11").await?.ok_or("not active")?;
        assert_eq!(
            (active.config.version, active.config.config.as_str()),
            (1, "{}")
        );
        assert_eq!(active.approval.signed, first.signed);
        assert!(matches!(
            approve(&db, &first).await,
            Err(CopierStoreError::Replayed)
        ));

        // Another version is a gap: the first may have read a signal as
        // nothing. An earlier gap's position stays, and its time if later.
        // As if version 1 was approved long ago.
        db.query("DELETE copier_gaps").await?.check()?;
        let now = OffsetDateTime::now_utc();
        let cursor = Cursor {
            instance_id: Uuid::from_bytes([5; 16]),
            seq: 7,
            last_gap_seq: 0,
            last_gap_at: now - Duration::hours(2),
        };
        save_cursor(&db, &cursor).await?;
        let gap = Gap {
            instance_id: cursor.instance_id,
            seq: 3,
            at: now - Duration::hours(2),
        };
        save_gap(&db, "11", &gap).await?;
        record_signal(&db, &signal_row("21", now - Duration::hours(1))).await?;
        let previous = || previous_signal_like(&db, "11", "31", now);
        assert!(matches!(previous().await?, PreviousSignal::Found(_)));
        approve(&db, &approval(2, "[2]", "{}")).await?;
        assert_eq!(previous().await?, PreviousSignal::Gap);
        let after = channel_gap(&db, "11").await?.ok_or("no gap")?;
        assert_eq!((after.instance_id, after.seq), (gap.instance_id, 3));
        assert!(after.at >= now - Duration::minutes(1));
        let late = Gap {
            at: now + Duration::hours(1),
            ..gap
        };
        save_gap(&db, "11", &late).await?;
        assert_eq!(channels(&db).await?[0].active_version, Some(2));
        // A new draft leaves the active version alone.
        let renamed = Draft {
            name: "Renamed".into(),
            guild_id: "2".into(),
            changed_by: "jarvis".into(),
            ..draft("11", "[3]")
        };
        let before = channel(&db, "11").await?;
        assert_eq!(insert_version(&db, &renamed).await?, 3);
        assert_eq!(channel(&db, "11").await?, before);
        deactivate(&db, "11", "owner").await?;
        assert_eq!(active_config(&db, "11").await?, None);
        assert!(matches!(
            deactivate(&db, "12", "owner").await,
            Err(CopierStoreError::NotFound)
        ));
        // Back to version 1: the owner now saw no active config.
        approve(&db, &approval(1, "{}", "")).await?;
        let kept = channel_gap(&db, "11").await?.ok_or("no gap")?;
        assert!(kept.at > now + Duration::minutes(59));

        for other in 100..100 + MAX_CHANNELS - 1 {
            insert_version(&db, &draft(&other.to_string(), "{}")).await?;
        }
        assert!(matches!(
            insert_version(&db, &draft("99", "{}")).await,
            Err(CopierStoreError::Full)
        ));
        assert_eq!(channels(&db).await?.len(), MAX_CHANNELS);
        assert_eq!(insert_version(&db, &draft("11", "[4]")).await?, 4);
        let huge = draft("11", &" ".repeat(MAX_CONFIG_BYTES + 1));
        assert!(matches!(
            insert_version(&db, &huge).await,
            Err(CopierStoreError::InvalidData)
        ));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn signals_dispatches_and_cursor_round_trip_and_expire() -> TestResult {
        let db = database().await?;
        let now = OffsetDateTime::now_utc().replace_nanosecond(0)?;
        let ago = |days: i64| now - Duration::days(days);

        assert_eq!(cursor(&db).await?, None);
        let mut at = Cursor {
            instance_id: Uuid::from_bytes([5; 16]),
            seq: 1,
            last_gap_seq: 0,
            last_gap_at: ago(3),
        };
        save_cursor(&db, &at).await?;
        assert_eq!(cursor(&db).await?, Some(at));
        at.last_gap_seq = 6;
        at.seq = 8;
        save_cursor(&db, &at).await?;
        assert_eq!(cursor(&db).await?, Some(at));

        let entry = signal_row("21", ago(2));
        let mut followup = signal_row("22", ago(1));
        followup.outcome = Outcome::Followup {
            reply_to: None,
            actions: vec![],
        };
        followup.signal_like = false;
        followup.target_message_id = Some("21".into());
        record_signal(&db, &entry).await?;
        record_signal(&db, &followup).await?;
        let entry = stored(&entry, SignalKind::Entry);
        let followup = stored(&followup, SignalKind::Followup);
        assert_eq!(signal(&db, "21").await?.as_ref(), Some(&entry));
        assert_eq!(signal(&db, "22").await?.as_ref(), Some(&followup));
        assert_eq!(signal(&db, "404").await?, None);
        assert_eq!(
            previous_signal_like(&db, "11", "31", now).await?,
            PreviousSignal::Found(Box::new(entry.clone()))
        );
        // The gap rule: a gap in the stream, one after the message was
        // posted, or another ingest instance leaves no target.
        for gap in [
            Cursor {
                last_gap_seq: 7,
                ..at
            },
            Cursor {
                last_gap_at: ago(2) - CLOCK_DIFFERENCE,
                ..at
            },
            Cursor {
                instance_id: Uuid::from_bytes([6; 16]),
                ..at
            },
        ] {
            save_cursor(&db, &gap).await?;
            assert_eq!(
                previous_signal_like(&db, "11", "31", now).await?,
                PreviousSignal::Gap
            );
        }
        // So does a gap in this channel, but not one in another. Its time
        // never moves back; its seq counts only within the same instance.
        save_cursor(&db, &at).await?;
        let gap = |instance: u8, seq: u64, at: OffsetDateTime| Gap {
            instance_id: Uuid::from_bytes([instance; 16]),
            seq,
            at,
        };
        let just_before = ago(2) - CLOCK_DIFFERENCE - Duration::seconds(1);
        for (channel, gap, clear) in [
            ("12", gap(5, 7, ago(1)), true),
            ("11", gap(5, 6, just_before), true),
            ("11", gap(5, 7, just_before), false),
            ("11", gap(6, 7, just_before), true),
            ("11", gap(5, 6, ago(2)), false),
            ("11", gap(5, 6, just_before), false),
        ] {
            save_gap(&db, channel, &gap).await?;
            let previous = previous_signal_like(&db, "11", "31", now).await?;
            assert_eq!(previous != PreviousSignal::Gap, clear, "{channel} {gap:?}");
        }
        assert_eq!(
            previous_signal_like(&db, "11", "31", ago(2)).await?,
            PreviousSignal::None
        );
        assert_eq!(
            previous_signal_like(&db, "11", "32", now).await?,
            PreviousSignal::None
        );
        assert_eq!(signals(&db, now, 1).await?, std::slice::from_ref(&followup));
        assert_eq!(
            signals(&db, ago(1), 10).await?,
            std::slice::from_ref(&entry)
        );
        assert_eq!(signals(&db, now, 10).await?, [followup, entry]);

        let mut sent = dispatch_row("simulation:21", "21", ago(2));
        record_dispatch(&db, &sent).await?;
        sent.result = "opened".into();
        sent.trade = Some("{}".into());
        sent.t_reply = Some(ago(2));
        record_dispatch(&db, &sent).await?;
        assert_eq!(
            dispatches(&db, &["21".into(), "22".into()]).await?,
            [sent.clone()]
        );
        assert!(dispatches(&db, &vec![String::new(); MAX_LIST + 1])
            .await
            .is_err());

        // 40 days old: only chatter goes, also when an edit replaced the
        // row. 400 days old: gone with its dispatch, unless a trade is open
        // or its outcome is not known.
        for (id, days) in [
            ("1", 40),
            ("2", 40),
            ("3", 400),
            ("4", 40),
            ("5", 40),
            ("6", 400),
            ("7", 400),
            ("8", 400),
            ("9", 400),
        ] {
            let mut row = signal_row(id, ago(days));
            if id == "1" || id == "4" {
                row.outcome = Outcome::Skipped(SkipReason::NoMatch);
                row.signal_like = id == "4"; // It was unreadable.
            }
            if id == "5" {
                row.outcome = Outcome::Followup {
                    reply_to: None,
                    actions: vec![],
                };
                row.signal_like = false;
            }
            record_signal(&db, &row).await?;
        }
        let trade = |phase| serde_json::to_string(&trade_status(phase)).unwrap();
        let (open, closed) = (&trade(TradePhase::Open), &trade(TradePhase::Closed));
        for (id, days, result, trade) in [
            ("2", 40, "accepted", None),
            ("3", 400, "rejected", None),
            ("6", 400, "pending", None),
            ("7", 400, "outcome_unknown", None),
            ("8", 400, "accepted", Some(open)),
            ("9", 400, "accepted", Some(closed)),
            ("10", 400, "gone_from_ledger", Some(open)),
        ] {
            let dispatch = Dispatch {
                result: result.into(),
                trade: trade.map(Into::into),
                ..dispatch_row(&format!("simulation:{id}"), id, ago(days))
            };
            record_dispatch(&db, &dispatch).await?;
        }
        let edited = Signal {
            edited_at: Some(ago(39)),
            ..signal_row("2", ago(40))
        };
        record_signal(&db, &edited).await?;
        // A follow-up goes with its entry, however old it is.
        for (id, target) in [("31", "8"), ("32", "9"), ("33", "9")] {
            add_followup(&db, &reply(id, target, now), None).await?;
        }
        db.query(
            "UPDATE copier_followups SET t_added = time::now() - 400d \
             WHERE message_id IN ['31', '32']",
        )
        .await?
        .check()?;
        assert_eq!(prune(&db).await?, 7);
        let left = open_followups(&db).await?;
        let left: Vec<_> = left.iter().map(|f| f.request.message_id.as_str()).collect();
        assert_eq!(left, ["31", "33"]);
        for (id, kept) in [
            ("1", false),
            ("2", true),
            ("3", false),
            ("4", true),
            ("5", true),
            ("6", true),
            ("7", true),
            ("8", true),
            ("9", false),
        ] {
            assert_eq!(signal(&db, id).await?.is_some(), kept, "{id}");
        }
        let ids: Vec<String> = ["2", "3", "6", "7", "8", "9", "10", "21"]
            .map(Into::into)
            .into();
        let left = dispatches(&db, &ids).await?;
        assert_eq!(
            left.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            [
                "simulation:21",
                "simulation:2",
                "simulation:6",
                "simulation:7",
                "simulation:8"
            ]
        );
        assert_eq!(prune(&db).await?, 0);
        Ok(())
    }

    /// The cases the preview is tested with, over stored signals.
    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn stored_follow_ups_are_linked_like_in_the_preview() -> TestResult {
        use crate::copier::{config, ingest::HistoryMessage, link};
        let db = database().await?;
        let start = OffsetDateTime::now_utc().replace_nanosecond(0)?;
        let cursor = Cursor {
            instance_id: Uuid::from_bytes([5; 16]),
            seq: 0,
            last_gap_seq: 0,
            last_gap_at: start,
        };
        save_cursor(&db, &cursor).await?;
        let document = config::tests::document().to_string();
        let config = config::Config::parse(&document)?;
        for (index, (id, author, text, reply_to, expected)) in (1..).zip(link::tests::CASES) {
            let mut message = HistoryMessage::fixture(id, author, text, reply_to);
            let outcome = link::read(config.template(), &mut message);
            if outcome == Outcome::Skipped(SkipReason::AuthorNotAllowed) {
                continue; // Never stored.
            }
            let posted_at = start + Duration::minutes(index);
            let mut target = None;
            if matches!(outcome, Outcome::Followup { .. }) {
                let candidate =
                    link::stored_candidate(&db, "11", author, posted_at, reply_to).await?;
                target = link::target(candidate).ok();
            }
            assert_eq!(target.as_deref(), expected, "{id}");
            let signal = Signal {
                seq: index as u64,
                signal_like: link::is_signal_like(&outcome),
                outcome,
                target_message_id: target,
                ..signal_row(id, posted_at)
            };
            record_signal(&db, &signal).await?;
        }
        // A reply never reaches into another channel.
        assert_eq!(
            link::stored_candidate(&db, "12", "31", start, Some("2")).await?,
            link::Candidate::Reply(None)
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn an_edit_never_hides_a_signal_or_moves_it_past_a_gap() -> TestResult {
        let db = database().await?;
        let now = OffsetDateTime::now_utc().replace_nanosecond(0)?;
        let edit = |id: &str, minute: i64, outcome: Outcome, signal_like: bool| Signal {
            // An edit arrives later in the stream, here from a new instance.
            seq: 99,
            instance_id: Uuid::from_bytes([6; 16]),
            edited_at: Some(now + Duration::minutes(minute)),
            outcome,
            signal_like,
            ..signal_row(id, now)
        };
        let no_match = || Outcome::Skipped(SkipReason::NoMatch);

        let original = signal_row("1", now);
        let at = Cursor {
            instance_id: original.instance_id,
            seq: 99,
            last_gap_seq: 6,
            last_gap_at: now - Duration::hours(1),
        };
        record_signal(&db, &original).await?;
        // Without a cursor nothing is known to be complete.
        let later = now + Duration::hours(1);
        assert_eq!(
            previous_signal_like(&db, "11", "31", later).await?,
            PreviousSignal::Gap
        );
        save_cursor(&db, &at).await?;
        record_signal(&db, &edit("1", 2, no_match(), false)).await?;
        let mut expected = stored(&original, SignalKind::Entry);
        expected.signal.edited_at = Some(now + Duration::minutes(2));
        expected.edit_outcome = Some(json_of(&no_match()));
        assert_eq!(
            previous_signal_like(&db, "11", "31", later).await?,
            PreviousSignal::Found(Box::new(expected.clone()))
        );
        // The original event or an older edit again changes nothing.
        record_signal(&db, &original).await?;
        record_signal(&db, &edit("1", 1, entry_outcome(1), true)).await?;
        assert_eq!(signal(&db, "1").await?.as_ref(), Some(&expected));
        // Another entry does not replace the first one either.
        record_signal(&db, &edit("1", 3, entry_outcome(2500), true)).await?;
        expected.signal.edited_at = Some(now + Duration::minutes(3));
        expected.edit_outcome = Some(json_of(&entry_outcome(2500)));
        assert_eq!(signal(&db, "1").await?.as_ref(), Some(&expected));

        // An entry is signal-like whatever the caller says.
        let mut unmarked = signal_row("3", now);
        unmarked.signal_like = false;
        record_signal(&db, &unmarked).await?;
        assert!(signal(&db, "3")
            .await?
            .is_some_and(|s| s.signal.signal_like));

        // A live copy of the same event, and only that, clears `backfilled`.
        let mut copy = signal_row("4", now);
        copy.backfilled = true;
        record_signal(&db, &copy).await?;
        let mut other = edit("4", 1, entry_outcome(2400), true);
        record_signal(&db, &other).await?;
        copy.backfilled = false;
        record_signal(&db, &copy).await?;
        assert!(signal(&db, "4").await?.is_some_and(|s| s.signal.backfilled));
        record_signal(&db, &other).await?;
        let live = signal(&db, "4").await?.ok_or("no signal")?;
        assert!(!live.signal.backfilled);
        assert_eq!(live.signal.seq, 7);
        other.backfilled = true;
        record_signal(&db, &other).await?;
        assert_eq!(signal(&db, "4").await?, Some(live));

        // Edited into an entry, then away again: the entry stays.
        let mut chatter = signal_row("2", now);
        chatter.outcome = no_match();
        chatter.signal_like = false;
        record_signal(&db, &chatter).await?;
        record_signal(&db, &edit("2", 1, entry_outcome(2400), true)).await?;
        record_signal(&db, &edit("2", 2, no_match(), false)).await?;
        let kept = signal(&db, "2").await?.ok_or("no signal")?;
        assert_eq!(kept.kind, SignalKind::Entry);
        assert_eq!(kept.signal.outcome, json_of(&entry_outcome(2400)));
        assert_eq!(kept.edit_outcome, Some(json_of(&no_match())));
        assert!(kept.signal.signal_like);
        assert_eq!(
            (kept.signal.seq, kept.signal.instance_id),
            (7, original.instance_id)
        );
        Ok(())
    }

    /// Runs on SurrealKV in CI: the memory engine misses write conflicts.
    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn concurrent_writes_keep_the_limits_and_report_conflicts() -> TestResult {
        let db = database().await?;
        for id in 100..100 + MAX_CHANNELS - 1 {
            insert_version(&db, &draft(&id.to_string(), "{}")).await?;
        }
        // One place left: one of two new channels gets it.
        let (a, b) = (draft("11", "{}"), draft("12", "{}"));
        let (a, b) = tokio::join!(insert_version(&db, &a), insert_version(&db, &b));
        assert_eq!(u8::from(a.is_ok()) + u8::from(b.is_ok()), 1, "{a:?} {b:?}");
        assert!(matches!(
            a.and(b),
            Err(CopierStoreError::Conflict | CopierStoreError::Full)
        ));
        assert_eq!(channels(&db).await?.len(), MAX_CHANNELS);

        // Two approvals of what the owner saw as inactive: one wins.
        let inactive = || Approval {
            channel_id: "100".into(),
            ..approval(1, "{}", "")
        };
        let (a, b) = (inactive(), inactive());
        let (a, b) = tokio::join!(approve(&db, &a), approve(&db, &b));
        assert_eq!(u8::from(a.is_ok()) + u8::from(b.is_ok()), 1, "{a:?} {b:?}");
        assert!(matches!(a.and(b), Err(CopierStoreError::Conflict)));

        // Those may have run one after the other. Here they surely overlap:
        // another connection writes a row, waits, and commits after the real
        // function did. It fails exactly when both wrote the same row.
        let other = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
        other
            .signin(Root {
                username: env::var("JARVIS_SURREAL_TEST_USER")?,
                password: env::var("JARVIS_SURREAL_TEST_PASS")?,
            })
            .await?;
        let ns: Option<String> = db.query("RETURN session::ns()").await?.take_serde(0)?;
        jarvis_store::testing::use_scratch(&other, ns.ok_or("namespace")?, "core").await?;
        let hold = |table: &str, key: &str| {
            let (other, rid) = (other.clone(), RecordId::new(table, key));
            let field = if table == "copier_guards" {
                "touched_at"
            } else {
                "changed_at"
            };
            async move {
                let query = format!(
                    "BEGIN TRANSACTION; UPSERT $rid SET {field} = time::now() RETURN NONE; \
                     SLEEP 2s; COMMIT TRANSACTION;"
                );
                run(&other, &query, rid, json!({})).await.map(drop)
            }
        };
        let later = || tokio::time::sleep(std::time::Duration::from_millis(500));
        for (key, conflicts) in [("other", false), ("create", true)] {
            let (held, inserted) = tokio::join!(hold("copier_guards", key), async {
                later().await;
                insert_version(&db, &draft("101", "{}")).await
            });
            inserted?;
            assert_eq!(
                matches!(held, Err(CopierStoreError::Conflict)),
                conflicts,
                "{held:?}"
            );
            assert_eq!(held.is_err(), conflicts);
        }
        for (key, seen, conflicts) in [("102", "", false), ("101", "{}", true)] {
            let approval = Approval {
                channel_id: "101".into(),
                ..approval(1, "{}", seen)
            };
            let (held, approved) = tokio::join!(hold("copier_channels", key), async {
                later().await;
                approve(&db, &approval).await
            });
            approved?;
            assert_eq!(
                matches!(held, Err(CopierStoreError::Conflict)),
                conflicts,
                "{held:?}"
            );
            assert_eq!(held.is_err(), conflicts);
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn database_errors_never_quote_the_value() -> TestResult {
        let db = database().await?;
        let mut bad = signal_row("1", OffsetDateTime::now_utc());
        bad.reason = Some("Buy gold NOW".into());
        let error = record_signal(&db, &bad).await.unwrap_err();
        assert!(matches!(error, CopierStoreError::Database(_)), "{error:?}");
        assert!(!format!("{error} {error:?}").contains("gold"));
        Ok(())
    }

    #[test]
    fn a_stop_is_done_only_when_the_broker_says_so() {
        let now = OffsetDateTime::now_utc();
        let row = |result: &str, trade: &str| Dispatch {
            result: result.into(),
            trade: (!trade.is_empty()).then(|| trade.into()),
            ..dispatch_row("simulation:1", "1", now)
        };
        let gone = r#"{"phase":"open","entries_resting":false}"#;
        let rests = r#"{"phase":"open","entries_resting":true}"#;
        let lost = TradeStatus {
            issue: Some(TradeIssue::OrderUnresolved),
            ..trade_status(TradePhase::Open)
        };
        let lost = &serde_json::to_string(&lost).unwrap();
        for (rows, expected) in [
            (vec![], (0, true, false)),
            (vec![row(PENDING, "")], (0, true, false)),
            (vec![row(OUTCOME_UNKNOWN, "")], (1, false, false)),
            (vec![row("accepted", gone)], (0, true, false)),
            (vec![row("accepted", lost)], (0, true, true)),
            (
                vec![row("accepted", gone), row("accepted", rests)],
                (0, false, false),
            ),
            // A broker that does not say, or an unreadable row.
            (
                vec![row("accepted", r#"{"phase":"open"}"#)],
                (0, false, false),
            ),
            (vec![row("accepted", "x")], (0, false, false)),
        ] {
            let expected = StopState {
                entries_in_flight: expected.0,
                resting_entries_cancelled: expected.1,
                order_unresolved: expected.2,
            };
            assert_eq!(
                StopState::of(&rows, Environment::Simulation),
                expected,
                "{rows:?}"
            );
            assert!(StopState::of(&rows, Environment::Production).resting_entries_cancelled);
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_dispatch_moves_only_forward() -> TestResult {
        let db = database().await?;
        let now = OffsetDateTime::now_utc();
        let add = |id: &str| NewDispatch {
            id: format!("simulation:{id}"),
            message_id: id.split('-').next().unwrap_or(id).into(),
            channel_id: "11".into(),
            environment: Environment::Simulation,
            config_version: 3,
            intent: intent(),
            edited_at: None,
        };
        let state = |id: &str| {
            let (db, wanted) = (db.clone(), add(id));
            async move {
                let rows = dispatches(&db, &[wanted.message_id]).await.unwrap();
                let row = rows.into_iter().find(|row| row.id == wanted.id);
                row.map(|row| (row.result, row.reason.unwrap_or_default()))
            }
        };
        let is = |result: &str, reason: &str| Some((result.to_owned(), reason.to_owned()));
        record_signal(&db, &signal_row("1", now)).await?;

        // Queued once; again after a restart, as long as it has not left.
        assert!(add_entry(&db, &add("1")).await?);
        assert!(add_entry(&db, &add("1")).await?);
        // An edit takes its place. The old text, read again, changes nothing.
        assert!(add_entry(&db, &add("1-e5")).await?);
        assert_eq!(state("1").await, is("skipped", "superseded"));
        assert!(!add_entry(&db, &add("1")).await?);
        assert!(!mark_sent(&db, "simulation:1", now).await?);
        assert_eq!(state("1-e5").await, is(PENDING, ""));

        // Sent: not twice, not skipped, and no newer text beside it.
        let id = "simulation:1-e5";
        assert!(mark_sent(&db, id, now).await?);
        assert!(!mark_sent(&db, id, now).await?);
        assert!(!skip(&db, id, "too_old").await?);
        skip_waiting(&db, Waiting::Message("1"), "deleted").await?;
        assert!(!add_entry(&db, &add("1-e6")).await?);
        assert_eq!(state("1-e6").await, None);
        // That one is on its way, and is not sent again when it opens nothing.
        assert_eq!(state("1-e5").await, is(OUTCOME_UNKNOWN, "superseded"));
        assert!(mark_unsent(&db, id, now).await?);
        assert_eq!(state("1-e5").await, is("skipped", "superseded"));
        assert!(!mark_sent(&db, id, now).await?);
        // Without a change it may be, after the broker was busy.
        let id = "simulation:1-e7";
        assert!(add_entry(&db, &add("1-e7")).await?);
        assert!(mark_sent(&db, id, now).await?);
        let other = now - Duration::seconds(1);
        assert!(!mark_unsent(&db, id, other).await?);
        assert!(mark_unsent(&db, id, now).await?);
        assert_eq!(state("1-e7").await, is(PENDING, ""));
        assert!(mark_sent(&db, id, now).await?);

        // The first outcome stays.
        let open = r#"{"phase":"open"}"#;
        let accepted = Settled {
            result: "accepted",
            reason: None,
            trade: Some(open),
        };
        let replied = now + Duration::seconds(10);
        assert!(settle(&db, id, &accepted, replied).await?);
        let failed = Settled {
            result: "failed",
            reason: Some("busy"),
            trade: None,
        };
        assert!(!settle(&db, id, &failed, replied).await?);
        assert!(!mark_unsent(&db, id, now).await?);
        assert!(!mark_sent(&db, id, now).await?);
        // An answer asked for before the reply came in is old news.
        let earlier = replied - Duration::seconds(1);
        assert!(!update_trade(&db, id, "{}", earlier).await?);
        assert!(!mark_gone(&db, id, earlier).await?);
        let open_rows = open_dispatches(&db, Some("11")).await?;
        assert_eq!(open_rows.len(), 1);
        assert_eq!(open_rows[0].config_version, 3);
        let stored: Intent = serde_json::from_str(&open_rows[0].intent)?;
        assert_eq!(stored, intent());
        assert_eq!(open_rows[0].trade.as_deref(), Some(open));
        assert!(open_dispatches(&db, Some("12")).await?.is_empty());
        assert!(mark_gone(&db, id, replied).await?);
        assert!(!update_trade(&db, id, open, replied + Duration::hours(1)).await?);
        assert!(open_dispatches(&db, None).await?.is_empty());

        // Given up before it left, and then replaced by a newer text.
        record_signal(&db, &signal_row("2", now)).await?;
        assert!(add_entry(&db, &add("2")).await?);
        skip_waiting(&db, Waiting::Message("2"), "deleted").await?;
        assert_eq!(state("2").await, is("skipped", "deleted"));
        assert!(add_entry(&db, &add("2-e7")).await?);
        assert!(skip(&db, "simulation:2-e7", "too_old").await?);
        assert!(!mark_sent(&db, "simulation:2-e7", now).await?);

        // The edited text was fetched first. The first text is never queued
        // after that, and changes nothing. The live edit is.
        let edited = |id: &str, seconds: i64| NewDispatch {
            edited_at: Some(now + Duration::seconds(seconds)),
            ..add(id)
        };
        let text = |seconds: i64| Signal {
            edited_at: Some(now + Duration::seconds(seconds)),
            ..signal_row("6", now)
        };
        record_signal(&db, &text(5)).await?;
        assert!(!add_entry(&db, &add("6")).await?);
        assert_eq!(state("6").await, None);
        assert!(add_entry(&db, &edited("6-e5", 5)).await?);
        assert!(!add_entry(&db, &add("6")).await?);
        assert!(!add_entry(&db, &edited("6-e4", 4)).await?);
        assert_eq!(state("6-e5").await, is(PENDING, ""));
        // It is sent, but not once a newer text is known.
        assert!(mark_sent(&db, "simulation:6-e5", now).await?);
        assert!(mark_unsent(&db, "simulation:6-e5", now).await?);
        record_signal(&db, &text(7)).await?;
        assert!(!mark_sent(&db, "simulation:6-e5", now).await?);
        assert!(!add_entry(&db, &edited("6-e5", 5)).await?);
        skip_waiting(&db, Waiting::Message("6"), "deleted").await?;

        for (id, which) in [
            ("3", Waiting::Channel("11")),
            ("4", Waiting::Before(now + Duration::hours(1))),
            ("5", Waiting::All),
        ] {
            record_signal(&db, &signal_row(id, now)).await?;
            assert!(add_entry(&db, &add(id)).await?);
            let others = [
                Waiting::Channel("12"),
                Waiting::Message("1"),
                Waiting::Before(now - Duration::hours(1)),
            ];
            for other in others {
                skip_waiting(&db, other, "gap").await?;
            }
            assert_eq!(state(id).await, is(PENDING, ""));
            skip_waiting(&db, which, "gap").await?;
            assert_eq!(state(id).await, is("skipped", "gap"));
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
    async fn a_follow_up_is_kept_as_it_is_sent_and_ends_its_waiting_entry() -> TestResult {
        let db = database().await?;
        let now = OffsetDateTime::now_utc().replace_nanosecond(0)?;
        let entry = |id: &str| NewDispatch {
            id: format!("simulation:{id}"),
            message_id: id.split('-').next().unwrap_or(id).into(),
            channel_id: "11".into(),
            environment: Environment::Simulation,
            config_version: 3,
            intent: intent(),
            edited_at: None,
        };
        let entry_state = |id: &'static str| {
            let db = db.clone();
            async move {
                let rows = dispatches(&db, &[id.into()]).await.unwrap();
                let row = rows.into_iter().next().unwrap();
                (row.result, row.reason.unwrap_or_default())
            }
        };
        let is = |result: &str, reason: &str| (result.to_owned(), reason.to_owned());
        let state = |row: &Followup| (row.result.clone(), row.reason.clone().unwrap_or_default());

        // Its entry still waits: that one is given up, and no edit brings it
        // back. Read again, the follow-up stays as it was.
        assert!(add_entry(&db, &entry("1")).await?);
        let first = add_followup(&db, &reply("2", "1", now), None).await?;
        assert_eq!(first.request, reply("2", "1", now));
        assert_eq!(state(&first), is(PENDING, ""));
        assert_eq!(entry_state("1").await, is("skipped", "followed_up"));
        assert!(!add_entry(&db, &entry("1-e5")).await?);
        let again = add_followup(&db, &reply("2", "1", now), Some("late")).await?;
        assert_eq!(again, first);

        // The same when the follow-up itself is not sent. An entry on its way
        // is not sent again.
        assert!(add_entry(&db, &entry("3")).await?);
        assert!(mark_sent(&db, "simulation:3", now).await?);
        let late = add_followup(&db, &reply("4", "3", now), Some("late")).await?;
        assert_eq!(state(&late), is("skipped", "late"));
        assert_eq!(late.request.actions, reply("4", "3", now).actions);
        assert_eq!(entry_state("3").await, is(OUTCOME_UNKNOWN, "followed_up"));
        assert!(mark_unsent(&db, "simulation:3", now).await?);
        assert_eq!(entry_state("3").await, is("skipped", "followed_up"));
        assert!(!mark_followup_sent(&db, "simulation:4", now).await?);

        // Fetched first, and its live copy after that. Not when it left, was
        // given up for another reason, or is late itself.
        let again = add_followup(&db, &reply("4", "3", now), Some("late")).await?;
        assert_eq!(state(&again), is("skipped", "late"));
        let live = add_followup(&db, &reply("4", "3", now), None).await?;
        assert_eq!(state(&live), is(PENDING, ""));
        assert_eq!(live.t_added, late.t_added);
        assert_eq!(followup_target(&db, "4").await?.as_deref(), Some("3"));
        assert_eq!(followup_target(&db, "3").await?, None);
        skip_followups(&db, "4", "deleted").await?;
        let again = add_followup(&db, &reply("4", "3", now), None).await?;
        assert_eq!(state(&again), is("skipped", "deleted"));

        // Deleted while it was late.
        add_followup(&db, &reply("11", "1", now), Some("late")).await?;
        skip_followups(&db, "11", "deleted").await?;
        let again = add_followup(&db, &reply("11", "1", now), None).await?;
        assert_eq!(state(&again), is("skipped", "deleted"));

        // The edited text was fetched first. Its first text comes after that
        // and is no new work, also not for its entry. The live edit replaces
        // what waits, also when one copy did not say what it answers.
        assert!(add_entry(&db, &entry("12")).await?);
        let fetched = Signal {
            edited_at: Some(now),
            ..signal_row("13", now)
        };
        record_signal(&db, &fetched).await?;
        let first = add_followup(&db, &reply("13", "12", now), None).await?;
        assert_eq!(state(&first), is("skipped", "superseded"));
        assert_eq!(entry_state("12").await, is(PENDING, ""));
        let edit = NewFollowup {
            edited_at: Some(now),
            ..reply("13-e5", "12", now)
        };
        add_followup(&db, &edit, Some("late")).await?;
        let older = NewFollowup {
            link: Link::LastSignal,
            edited_at: Some(now),
            ..reply("13-e4", "12", now)
        };
        let older = add_followup(&db, &older, None).await?;
        assert_eq!(state(&older), is(PENDING, ""));
        let edited = add_followup(&db, &edit, None).await?;
        assert_eq!(state(&edited), is(PENDING, ""));
        let mut open = open_followups(&db).await?;
        open.retain(|row| row.request.message_id == "13");
        assert_eq!(open, [edited]);
        // Not sent any more once a newer text is known, also before that one
        // has its own row.
        let id = "simulation:13-e5";
        assert!(mark_followup_sent(&db, id, now).await?);
        assert!(mark_followup_unsent(&db, id, now).await?);
        let newer = Signal {
            edited_at: Some(now + Duration::seconds(1)),
            ..fetched
        };
        record_signal(&db, &newer).await?;
        assert!(!mark_followup_sent(&db, id, now).await?);
        skip_followups(&db, "13", "deleted").await?;
        // A deletion has no time, and is never the older text.
        let deletion = NewFollowup {
            link: Link::Delete,
            ..reply("13-d", "13", now)
        };
        let deletion = add_followup(&db, &deletion, None).await?;
        assert_eq!(state(&deletion), is(PENDING, ""));
        // Read again, it does not end itself.
        skip_followups(&db, "13", "deleted").await?;
        assert!(open_followups(&db).await?.contains(&deletion));
        assert!(skip_followup(&db, "simulation:13-d", "late").await?);
        // A change of an entry that opened nothing does not hold up a later
        // text of it.
        let change = NewFollowup {
            link: Link::Edit,
            ..reply("14-e5", "14", now)
        };
        add_followup(&db, &change, Some("target_not_traded")).await?;
        assert!(add_entry(&db, &entry("14-e6")).await?);
        // One that cancels it does, whether there was anything to cancel yet.
        let cancel = |id: &str, target: &str| NewFollowup {
            link: Link::Edit,
            actions: vec![Action::Cancel],
            ..reply(id, target, now)
        };
        add_followup(&db, &cancel("15-e5", "15"), None).await?;
        assert!(!add_entry(&db, &entry("15-e6")).await?);
        assert!(skip_followup(&db, "simulation:15-e5", "target_not_traded").await?);
        let unsent = NewFollowup {
            target_message_id: None,
            link: Link::LastSignal,
            ..cancel("16-e5", "16")
        };
        add_followup(&db, &unsent, Some("edited_entry")).await?;
        assert!(!add_entry(&db, &entry("16-e6")).await?);

        // An edit takes the place of what did not leave, and its actions are
        // the ones that are sent, also when the first text is read again.
        let edit = NewFollowup {
            actions: vec![Action::CloseAll],
            edited_at: Some(now),
            ..reply("2-e5", "1", now)
        };
        let edited = add_followup(&db, &edit, None).await?;
        assert_eq!(edited.request, edit);
        add_followup(&db, &reply("2", "1", now), None).await?;
        let open = open_followups(&db).await?;
        assert_eq!(open, [edited]);

        // Sent, and known to have done nothing: it waits again. Lost: it is
        // sent again.
        let id = "simulation:2-e5";
        assert!(mark_followup_sent(&db, id, now).await?);
        let other = now - Duration::seconds(1);
        assert!(!mark_followup_unsent(&db, id, other).await?);
        assert!(mark_followup_unsent(&db, id, now).await?);
        assert_eq!(state(&open_followups(&db).await?[0]), is(PENDING, ""));
        assert!(mark_followup_sent(&db, id, now).await?);
        let later = now + Duration::seconds(1);
        assert!(mark_followup_sent(&db, id, later).await?);
        let sent = open_followups(&db).await?;
        assert_eq!(sent[0].t_sent, Some(later));
        assert_eq!(sent[0].request, edit);
        // Edited before it is known what became of that: the old text is never
        // sent again, also when it did nothing.
        let newer = add_followup(&db, &reply("2-e6", "1", now), None).await?;
        assert_eq!(state(&newer), is(PENDING, ""));
        let old = &open_followups(&db).await?[0];
        assert_eq!(old.request.id, id);
        assert_eq!(state(old), is(OUTCOME_UNKNOWN, "superseded"));
        assert!(!mark_followup_sent(&db, id, later).await?);
        assert!(mark_followup_unsent(&db, id, later).await?);
        assert_eq!(open_followups(&db).await?, [newer]);
        // Such a message is no entry either. What did not leave has no outcome.
        let id = "simulation:2-e6";
        assert!(!settle_followup(&db, id, "applied", None, &[], later).await?);
        assert!(mark_followup_sent(&db, id, later).await?);
        assert!(!add_entry(&db, &entry("2-e7")).await?);

        // The first outcome stays.
        let left_out = [Skipped {
            action: Action::CloseAll,
            reason: LeftOut::NoPosition,
        }];
        assert!(settle_followup(&db, id, "applied", None, &left_out, later).await?);
        assert!(!settle_followup(&db, id, "duplicate", None, &[], later).await?);
        assert!(!mark_followup_sent(&db, id, later).await?);
        // Only now an edit comes too late.
        let too_late = add_followup(&db, &reply("2-e8", "1", now), None).await?;
        assert_eq!(state(&too_late), is("skipped", "already_sent"));
        assert!(open_followups(&db).await?.is_empty());
        let stored: Vec<String> = db
            .query("SELECT VALUE left_out FROM copier_followups WHERE result = 'applied'")
            .await?
            .check()?
            .take_serde(0)?;
        let stored: Vec<Skipped> = serde_json::from_str(&stored[0])?;
        assert_eq!(stored, left_out);

        // Deleted before it left, and after: that one can still be settled.
        add_followup(&db, &reply("5", "1", now), None).await?;
        skip_followups(&db, "5", "deleted").await?;
        assert!(!mark_followup_sent(&db, "simulation:5", now).await?);
        add_followup(&db, &reply("7", "1", now), None).await?;
        assert!(mark_followup_sent(&db, "simulation:7", now).await?);
        skip_followups(&db, "7", "deleted").await?;
        assert!(!mark_followup_sent(&db, "simulation:7", now).await?);
        assert!(settle_followup(&db, "simulation:7", "duplicate", None, &[], now).await?);

        // A list that is too long does not keep the row open.
        let long = vec![left_out[0]; 100];
        add_followup(&db, &reply("8", "1", now), None).await?;
        assert!(mark_followup_sent(&db, "simulation:8", now).await?);
        assert!(settle_followup(&db, "simulation:8", "applied", None, &long, now).await?);
        let row = &followups_of(&db, "8").await?[0];
        assert_eq!(state(row), is("applied", LEFT_OUT_TOO_LONG));
        assert_eq!((&row.left_out, row.t_first_sent), (&None, Some(now)));

        // Given up once, and told once; an outcome after that is told again.
        add_followup(&db, &reply("9", "1", now), None).await?;
        let id = "simulation:9";
        assert!(mark_followup_sent(&db, id, now).await?);
        assert!(mark_followup_sent(&db, id, later).await?);
        assert!(skip_followup(&db, id, "gave_up").await?);
        assert!(!skip_followup(&db, id, "late").await?);
        let untold = || async {
            let rows = untold_followups(&db).await.unwrap();
            rows.into_iter().find(|row| row.request.id == id)
        };
        let row = untold().await.unwrap();
        assert_eq!(state(&row), is(OUTCOME_UNKNOWN, "gave_up"));
        assert_eq!((row.t_first_sent, row.t_sent), (Some(now), Some(later)));
        let changed = Followup {
            reason: None,
            ..row.clone()
        };
        mark_told(&db, &[&changed]).await?;
        assert!(untold().await.is_some());
        mark_told(&db, &[&row]).await?;
        assert!(untold().await.is_none());
        assert!(settle_followup(&db, id, "applied", None, &left_out, later).await?);
        assert!(untold().await.is_some());

        // Told as not confirmed, and handled after all: only what is always
        // told is told again.
        for (id, link, action, again) in [
            ("20", Link::Reply, Action::CloseAll, true),
            ("21", Link::Edit, Action::Cancel, true),
            ("22", Link::Reply, Action::Cancel, false),
            ("23", Link::Reply, Action::MoveSlToEntry, false),
        ] {
            let asked = NewFollowup {
                link,
                actions: vec![action],
                ..reply(id, "1", now)
            };
            add_followup(&db, &asked, None).await?;
            assert!(mark_followup_sent(&db, &asked.id, now).await?);
            let is_untold = || async {
                let rows = untold_followups(&db).await.unwrap();
                rows.into_iter().find(|row| row.request.id == asked.id)
            };
            let row = is_untold().await.unwrap();
            mark_told(&db, &[&row]).await?;
            assert!(is_untold().await.is_none(), "{id}");
            assert!(settle_followup(&db, &asked.id, "handled", None, &[], later).await?);
            assert_eq!(is_untold().await.is_some(), again, "{id}");
        }

        // Without a target it is kept, and never sent.
        let unclear = NewFollowup {
            target_message_id: None,
            ..reply("10", "1", now)
        };
        let row = add_followup(&db, &unclear, Some("gap")).await?;
        assert_eq!(row.request, unclear);
        assert_eq!(followup_target(&db, "10").await?, None);

        // Changes of an entry each count, and leave its own row alone. Only an
        // earlier edit that did not leave is replaced.
        assert!(add_entry(&db, &entry("6")).await?);
        assert!(mark_sent(&db, "simulation:6", now).await?);
        let change = |id: &str, link| NewFollowup {
            link,
            ..reply(id, "6", now)
        };
        for (id, link) in [
            ("6-e1", Link::Edit),
            ("6-e2", Link::Edit),
            ("6-d", Link::Delete),
        ] {
            let row = add_followup(&db, &change(id, link), None).await?;
            assert_eq!(state(&row), is(PENDING, ""), "{id}");
        }
        assert_eq!(entry_state("6").await, is(OUTCOME_UNKNOWN, ""));
        let open = open_followups(&db).await?;
        let open: Vec<_> = open.iter().map(|f| f.request.id.as_str()).collect();
        assert_eq!(open, ["simulation:6-e2", "simulation:6-d"]);
        assert!(mark_followup_sent(&db, "simulation:6-e2", now).await?);
        let next = add_followup(&db, &change("6-e3", Link::Edit), None).await?;
        assert_eq!(state(&next), is(PENDING, ""));
        // Edited into an instruction: no change of it is left to send.
        let instruction = NewFollowup {
            target_message_id: None,
            ..reply("6-e4", "6", now)
        };
        add_followup(&db, &instruction, Some("edited_entry")).await?;
        let open = open_followups(&db).await?;
        let open: Vec<_> = open.iter().map(|f| f.request.id.as_str()).collect();
        assert_eq!(open, ["simulation:6-e2", "simulation:6-d"]);
        assert!(!mark_followup_sent(&db, "simulation:6-e2", now).await?);
        Ok(())
    }
}
