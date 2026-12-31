//! Read-only Discord message ingest for the signal copier.
//!
//! `jarvis-signal-ingest` holds the owner's Discord account token, listens to
//! an allowlist of guild channels over the gateway and hands their messages
//! to Core over a peer-uid checked Unix socket. It never sends a message,
//! reaction, typing or presence update, never joins anything, identifies
//! itself by its own name and stops when Discord refuses the session.
//! See `docs/SIGNAL_INGEST.md` for the protocol and the account risk.

pub mod creds;
pub mod discord;
pub mod gateway;
pub mod hub;
pub mod server;
#[cfg(test)]
mod tests;

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const DEFAULT_SOCKET: &str = "/run/jarvis-signal-ingest/ingest.sock";
pub const DEFAULT_STATE_DIR: &str = "/var/lib/jarvis-signal-ingest";
pub const MAX_REQUEST_BYTES: usize = 16 * 1024;
pub const MAX_CHANNELS: usize = 50;
pub const MAX_HISTORY_DAYS: u32 = 60;
pub const MAX_HISTORY_MESSAGES: u32 = 5000;
/// Discord's own limit for one message.
pub const MAX_CONTENT_CHARS: usize = 4000;
const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

/// Start JSON logging. tungstenite prints whole frames (the token in
/// IDENTIFY, message text) through `log` at trace level, so `log` output is
/// capped at info whatever `RUST_LOG` says.
pub fn init_logging() {
    jarvis_observability::init(true);
    log::set_max_level(log::LevelFilter::Info);
}

/// Discord id: a decimal string on the wire, never 0. Parsing it is also
/// what keeps request data out of URL paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Snowflake(u64);

impl Snowflake {
    pub fn created_at_ms(self) -> i64 {
        (self.0 >> 22) as i64 + DISCORD_EPOCH_MS
    }

    /// The smallest id a message created at `ms` can have.
    pub fn at_ms(ms: i64) -> Self {
        Self((ms.saturating_sub(DISCORD_EPOCH_MS).max(1) as u64) << 22)
    }

    pub fn now() -> Self {
        Self::at_ms(now_ms())
    }
}

impl TryFrom<String> for Snowflake {
    type Error = &'static str;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err("invalid id");
        }
        match raw.parse() {
            Ok(id) if id != 0 => Ok(Self(id)),
            _ => Err("invalid id"),
        }
    }
}

impl From<Snowflake> for String {
    fn from(id: Snowflake) -> Self {
        id.0.to_string()
    }
}

impl fmt::Display for Snowflake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

pub(crate) fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

/// One allowlisted guild channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channel {
    pub guild_id: Snowflake,
    pub channel_id: Snowflake,
}

/// The complete set of requests the service serves.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Status {},
    /// Replace the allowlist. An empty list disconnects from Discord.
    SetChannels {
        channels: Vec<Channel>,
    },
    ListGuilds {},
    ListChannels {
        guild_id: Snowflake,
    },
    /// Messages of one guild channel, newest first, as `message` lines
    /// followed by one `end` line.
    History {
        channel_id: Snowflake,
        days: u32,
        limit: u32,
    },
    /// Stream events after `after_seq` of `instance_id`. A first subscribe
    /// sends `after_seq` 0 and no instance.
    Subscribe {
        after_seq: u64,
        #[serde(default)]
        instance_id: Option<Uuid>,
    },
}

impl Request {
    /// Fixed name for audit logs.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Status {} => "status",
            Self::SetChannels { .. } => "set_channels",
            Self::ListGuilds {} => "list_guilds",
            Self::ListChannels { .. } => "list_channels",
            Self::History { .. } => "history",
            Self::Subscribe { .. } => "subscribe",
        }
    }
}

/// One line from the service, as `{"<variant>": <data>}`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Line<T> {
    Ok(T),
    Error(IngestError),
    /// History only.
    Message(Message),
    End(HistoryEnd),
    /// Subscribe only.
    Event(Event),
    Gap(Gap),
    Ping {
        state: State,
    },
}

/// Fixed codes: never the token, a URL or message text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum IngestError {
    #[error("invalid ingest request")]
    InvalidRequest,
    #[error("ingest is busy")]
    Busy,
    #[error("ingest request timed out")]
    Timeout,
    #[error("this caller may not send this request")]
    PeerNotAllowed,
    #[error("no usable Discord token")]
    NoCredentials,
    #[error("Discord refused the session")]
    SessionRefused,
    #[error("the account cannot read this")]
    Forbidden,
    #[error("not found, or not a guild channel")]
    NotFound,
    #[error("rate limited by Discord")]
    RateLimited,
    #[error("Discord unavailable")]
    Unavailable,
    #[error("unexpected answer from Discord")]
    BadResponse,
    #[error("ingest state unavailable")]
    StateUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Create,
    Update,
    Delete,
}

/// A message as Discord sent it. No `Debug`: the text must not reach a log.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub message_id: Snowflake,
    pub channel_id: Snowflake,
    pub guild_id: Snowflake,
    /// `None` for deletes, or when a partial update left it out.
    pub author_id: Option<Snowflake>,
    /// `None` for deletes only.
    pub content: Option<String>,
    pub content_truncated: bool,
    pub reply_to: Option<Snowflake>,
    /// A forward; its text is not in `content`.
    pub forwarded: bool,
    pub created_at_ms: i64,
    pub edited_at_ms: Option<i64>,
    /// `None` for deletes, or when a partial update left it out.
    pub has_attachments: Option<bool>,
}

#[derive(Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub kind: EventKind,
    /// Fetched or replayed after a lost connection, not received live. False
    /// does not mean fresh: the consumer still checks the message's age.
    pub backfilled: bool,
    #[serde(flatten)]
    pub message: Message,
}

/// Messages may be missing up to and including `seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub seq: u64,
    pub reason: GapReason,
    /// Set when the gap concerns one channel.
    pub channel_id: Option<Snowflake>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    /// The subscriber's position belongs to another service instance.
    Restarted,
    /// The subscriber was too far behind the ring.
    Overflow,
    /// Discord's session was lost: edits and deletes since then are unknown.
    SessionLost,
    /// A reconnect could not fetch everything that was missed.
    BackfillIncomplete,
    /// A message of an allowlisted channel had an unexpected shape.
    Undecodable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEnd {
    /// `message` lines sent. System messages are read but not sent.
    pub count: u32,
    /// False when `limit` messages were read before the start of the period.
    pub complete: bool,
    /// Messages with an unexpected shape, left out.
    pub undecodable: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscribeReply {
    pub instance_id: Uuid,
    pub next_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelsReply {
    pub channels: Vec<Channel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Guild {
    pub id: Snowflake,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuildChannel {
    pub id: Snowflake,
    pub name: String,
    pub parent_id: Option<Snowflake>,
    pub position: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    NoCredentials,
    /// No allowlisted channel, so no Discord connection.
    Idle,
    Connecting,
    Connected,
    BackingOff,
    /// Discord refused the session. Nothing is sent until a restart.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Issue {
    NoCredentials,
    SessionRefused,
    /// The stored allowlist was unreadable; the service started with none.
    StateReset,
    /// Discord rejected the guild subscription frame; it is no longer sent,
    /// and large guilds may deliver no messages.
    SubscriptionRefused,
}

/// Why the last gateway connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disconnect {
    ConnectFailed,
    /// Discord asked to wait (HTTP 429 or Retry-After on the gateway).
    RateLimited,
    HandshakeTimeout,
    HeartbeatTimeout,
    ReconnectRequested,
    InvalidSession,
    Closed,
    FrameTooLarge,
    ProtocolError,
    NoChannels,
    SessionRefused,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReply {
    pub version: String,
    pub instance_id: Uuid,
    pub state: State,
    pub issues: Vec<Issue>,
    pub channels: Vec<Channel>,
    pub next_seq: u64,
    pub connected_since_ms: Option<i64>,
    pub last_disconnect: Option<Disconnect>,
    pub last_close_code: Option<u16>,
}
