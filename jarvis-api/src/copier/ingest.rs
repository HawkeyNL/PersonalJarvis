//! Client for the local `jarvis-signal-ingest`: servers, channels, message
//! history and the live stream over its peer-uid checked Unix socket (docs/SIGNAL_INGEST.md). One
//! JSON request line, then one or more JSON reply lines.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Take};
use tokio::net::UnixStream;
use tokio::time::{timeout, timeout_at, Instant};
use uuid::Uuid;

/// Below the app's own 60 s. The ingest may wait longer for Discord's rate
/// limit; a list then fails and a history stops early.
const DEADLINE: Duration = Duration::from_secs(50);
/// Everything read for one request. 5000 ordinary messages are about 2 MB.
const MAX_REPLY_BYTES: u64 = 8 * 1024 * 1024;
/// The stream sends a ping after 15 quiet seconds, so this is a dead one.
const MAX_SILENCE: Duration = Duration::from_secs(45);
pub const MAX_MESSAGES: usize = 5000;
pub const MAX_GUILDS: usize = 200;
pub const MAX_CHANNELS: usize = 500;
/// Names come from Discord; the copier tables and the app take this many.
const MAX_NAME_CHARS: usize = 100;
/// UTF-16 units of one message the app takes, as JavaScript counts them.
const MAX_CONTENT_UNITS: usize = 4096;

/// Fixed codes, never message text. The first group is the ingest's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum IngestError {
    Busy,
    Timeout,
    NoCredentials,
    SessionRefused,
    Forbidden,
    NotFound,
    RateLimited,
    /// Every other code, and a socket that cannot be reached, is not served
    /// by the ingest's account or answers badly.
    #[serde(other)]
    Unavailable,
}

/// A server or channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing)]
    position: i64,
}

/// One message as the app shows it. No `Debug`: the text must not reach a log.
#[derive(Serialize)]
pub struct HistoryMessage {
    pub message_id: String,
    pub author_id: String,
    /// The ingest does not send it.
    author_name: Option<String>,
    pub content: String,
    pub(super) created_at_ms: i64,
    /// Set when the text is not the one first posted.
    pub(super) edited_at_ms: Option<i64>,
    pub has_attachments: bool,
    /// `content` is only what the author added, if anything.
    pub forwarded: bool,
    #[serde(skip)]
    pub reply_to: Option<String>,
    /// `content` is not the whole text, so it must not be parsed.
    #[serde(skip)]
    pub truncated: bool,
}

#[cfg(test)]
impl HistoryMessage {
    pub(super) fn fixture(id: &str, author: &str, text: &str, reply_to: Option<&str>) -> Self {
        Self {
            message_id: id.into(),
            author_id: author.into(),
            author_name: None,
            content: text.into(),
            created_at_ms: 1,
            edited_at_ms: None,
            has_attachments: false,
            forwarded: false,
            reply_to: reply_to.map(Into::into),
            truncated: false,
        }
    }
}

pub struct History {
    /// Newest first.
    pub messages: Vec<HistoryMessage>,
    /// False when messages of the period are missing.
    pub complete: bool,
}

#[derive(Deserialize)]
pub(super) struct WireMessage {
    pub message_id: String,
    pub channel_id: String,
    pub author_id: Option<String>,
    content: Option<String>,
    content_truncated: bool,
    reply_to: Option<String>,
    forwarded: bool,
    created_at_ms: i64,
    pub(super) edited_at_ms: Option<i64>,
    has_attachments: Option<bool>,
}

#[derive(Deserialize)]
struct End {
    complete: bool,
    undecodable: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Line<T> {
    Ok(T),
    Error(IngestError),
    Message(WireMessage),
    End(End),
    Event(Event),
    Gap(WireGap),
    Ping(IgnoredAny),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum EventKind {
    Create,
    Update,
    Delete,
}

/// A message in the live stream.
#[derive(Deserialize)]
pub(super) struct Event {
    pub seq: u64,
    pub kind: EventKind,
    /// Fetched or replayed after a lost connection.
    pub backfilled: bool,
    #[serde(flatten)]
    pub message: WireMessage,
}

/// Messages may be missing up to and including `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct WireGap {
    pub seq: u64,
    reason: GapReason,
    channel_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GapReason {
    BackfillIncomplete,
    Undecodable,
    /// Every other reason, known or not.
    #[serde(other)]
    Everywhere,
}

impl WireGap {
    /// The one channel it is about, or `None` when it counts for all. A lost
    /// session is reported per channel but concerns them all.
    pub fn only_in(&self) -> Option<&str> {
        match self.reason {
            GapReason::BackfillIncomplete | GapReason::Undecodable => self.channel_id.as_deref(),
            GapReason::Everywhere => None,
        }
    }
}

pub(super) enum Streamed {
    Event(Event),
    Gap(WireGap),
    Ping,
}

/// A channel in the ingest's allowlist.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Followed {
    pub guild_id: String,
    pub channel_id: String,
}

#[derive(Deserialize)]
pub(crate) struct Status {
    pub instance_id: Uuid,
    /// Fixed codes.
    pub state: String,
    pub issues: Vec<String>,
    pub channels: Vec<Followed>,
    pub next_seq: u64,
}

#[derive(Deserialize)]
struct SetReply {
    channels: Vec<Followed>,
}

#[derive(Deserialize)]
struct SubscribeReply {
    instance_id: Uuid,
    next_seq: u64,
}

/// The live stream. Dropping it ends the subscription.
pub(super) struct Subscription {
    pub instance_id: Uuid,
    /// What the stream will have next, as of the subscription.
    pub next_seq: u64,
    lines: Lines,
}

impl Subscription {
    /// Safe to cancel: a half-read line is continued by the next call.
    pub async fn next(&mut self) -> Result<Streamed, IngestError> {
        self.lines.reader.get_mut().set_limit(MAX_REPLY_BYTES);
        let line = timeout(MAX_SILENCE, self.lines.next::<IgnoredAny>())
            .await
            .map_err(|_| IngestError::Timeout)??;
        match line {
            Some(Line::Event(event)) => Ok(Streamed::Event(event)),
            Some(Line::Gap(gap)) => Ok(Streamed::Gap(gap)),
            Some(Line::Ping(_)) => Ok(Streamed::Ping),
            Some(Line::Error(error)) => Err(error),
            _ => Err(IngestError::Unavailable),
        }
    }
}

/// A Discord id: 1 to 20 digits.
pub fn is_id(id: &str) -> bool {
    (1..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

pub struct IngestClient {
    socket: PathBuf,
    uid: u32,
}

impl IngestClient {
    /// `uid` is the ingest's service uid: a socket served by any other
    /// process is refused before anything is sent.
    pub fn new(socket: impl Into<PathBuf>, uid: u32) -> Self {
        Self {
            socket: socket.into(),
            uid,
        }
    }

    pub async fn guilds(&self) -> Result<Vec<Named>, IngestError> {
        self.list(json!({"kind": "list_guilds"}), MAX_GUILDS).await
    }

    pub async fn channels(&self, guild_id: &str) -> Result<Vec<Named>, IngestError> {
        let request = json!({"kind": "list_channels", "guild_id": guild_id});
        self.list(request, MAX_CHANNELS).await
    }

    async fn list(&self, request: Value, max: usize) -> Result<Vec<Named>, IngestError> {
        let mut listed: Vec<Named> = self.call(request, DEADLINE).await?;
        if !listed.iter().all(|entry| is_id(&entry.id)) {
            return Err(IngestError::Unavailable);
        }
        listed.sort_by_key(|entry| entry.position);
        listed.truncate(max);
        for entry in &mut listed {
            entry.name = entry.name.chars().take(MAX_NAME_CHARS).collect();
        }
        Ok(listed)
    }

    pub(crate) async fn status(&self, limit: Duration) -> Result<Status, IngestError> {
        self.call(json!({"kind": "status"}), limit).await
    }

    /// Replace the allowlist. After an error it may still be applied.
    pub(super) async fn set_channels(
        &self,
        channels: &BTreeSet<Followed>,
        limit: Duration,
    ) -> Result<(), IngestError> {
        let request = json!({"kind": "set_channels", "channels": channels});
        let reply: SetReply = self.call(request, limit).await?;
        if reply.channels.into_iter().collect::<BTreeSet<_>>() != *channels {
            return Err(IngestError::Unavailable);
        }
        Ok(())
    }

    /// Follow the stream after `position`, an instance and its `seq`.
    pub(super) async fn subscribe(
        &self,
        position: Option<(Uuid, u64)>,
    ) -> Result<Subscription, IngestError> {
        let request = json!({
            "kind": "subscribe",
            "after_seq": position.map_or(0, |(_, seq)| seq),
            "instance_id": position.map(|(instance_id, _)| instance_id),
        });
        let (lines, reply): (_, SubscribeReply) = self.open(request, DEADLINE).await?;
        Ok(Subscription {
            instance_id: reply.instance_id,
            next_seq: reply.next_seq,
            lines,
        })
    }

    async fn call<T: DeserializeOwned>(
        &self,
        request: Value,
        limit: Duration,
    ) -> Result<T, IngestError> {
        self.open(request, limit).await.map(|(_, reply)| reply)
    }

    /// Send a request and read its `ok` line. More lines may follow.
    async fn open<T: DeserializeOwned>(
        &self,
        request: Value,
        limit: Duration,
    ) -> Result<(Lines, T), IngestError> {
        timeout(limit, async {
            let mut lines = self.send(request).await?;
            match lines.next().await? {
                Some(Line::Ok(reply)) => Ok((lines, reply)),
                Some(Line::Error(error)) => Err(error),
                _ => Err(IngestError::Unavailable),
            }
        })
        .await
        .map_err(|_| IngestError::Timeout)?
    }

    /// At most [`MAX_MESSAGES`]. When time or space runs out, or the ingest
    /// fails halfway, what was read so far is the answer, marked incomplete:
    /// it is the newest part.
    pub(super) async fn history(
        &self,
        channel_id: &str,
        days: u32,
    ) -> Result<History, IngestError> {
        let deadline = Instant::now() + DEADLINE;
        let request = json!({
            "kind": "history", "channel_id": channel_id, "days": days, "limit": MAX_MESSAGES,
        });
        let mut lines = timeout_at(deadline, self.send(request))
            .await
            .map_err(|_| IngestError::Timeout)??;
        let mut messages = Vec::new();
        let mut missing = false;
        loop {
            let line = match timeout_at(deadline, lines.next::<IgnoredAny>()).await {
                Err(_) if messages.is_empty() => return Err(IngestError::Timeout),
                Err(_) | Ok(Ok(None)) => break,
                Ok(line) => line?,
            };
            match line {
                Some(Line::Message(message)) if messages.len() < MAX_MESSAGES => {
                    if message.channel_id != channel_id {
                        return Err(IngestError::Unavailable);
                    }
                    match message.checked() {
                        Some(message) => messages.push(message),
                        None => missing = true,
                    }
                }
                Some(Line::End(end)) => {
                    return Ok(History {
                        messages,
                        complete: end.complete && end.undecodable == 0 && !missing,
                    });
                }
                Some(Line::Error(error)) if messages.is_empty() => return Err(error),
                Some(Line::Error(_)) => break,
                _ => return Err(IngestError::Unavailable),
            }
        }
        Ok(History {
            messages,
            complete: false,
        })
    }

    async fn send(&self, request: Value) -> Result<Lines, IngestError> {
        let unavailable = |_| IngestError::Unavailable;
        let mut stream = UnixStream::connect(&self.socket)
            .await
            .map_err(unavailable)?;
        if stream.peer_cred().map_err(unavailable)?.uid() != self.uid {
            return Err(IngestError::Unavailable);
        }
        // A busy ingest may answer and close before it reads the request.
        let _ = stream.write_all(format!("{request}\n").as_bytes()).await;
        Ok(Lines {
            reader: BufReader::new(stream.take(MAX_REPLY_BYTES)),
            line: Vec::new(),
        })
    }
}

struct Lines {
    reader: BufReader<Take<UnixStream>>,
    /// The part of the current line that was read.
    line: Vec<u8>,
}

impl Lines {
    /// The next line, or `None` when [`MAX_REPLY_BYTES`] were read. An answer
    /// that just stops is an error.
    async fn next<T: DeserializeOwned>(&mut self) -> Result<Option<Line<T>>, IngestError> {
        self.reader
            .read_until(b'\n', &mut self.line)
            .await
            .map_err(|_| IngestError::Unavailable)?;
        let line = std::mem::take(&mut self.line);
        if line.last() != Some(&b'\n') {
            return match self.reader.get_ref().limit() {
                0 => Ok(None),
                _ => Err(IngestError::Unavailable),
            };
        }
        // The parser's error may quote the text, so it is dropped here.
        serde_json::from_slice(&line)
            .map(Some)
            .map_err(|_| IngestError::Unavailable)
    }
}

impl WireMessage {
    /// `None` for a message the copier cannot use.
    pub(super) fn checked(self) -> Option<HistoryMessage> {
        let mut content = self.content.unwrap_or_default();
        let mut truncated = self.content_truncated;
        let mut units = 0;
        let cut = content.char_indices().find(|(_, c)| {
            units += c.len_utf16();
            units > MAX_CONTENT_UNITS
        });
        if let Some((at, _)) = cut {
            content.truncate(at);
            truncated = true;
        }
        let author_id = self.author_id?;
        (is_id(&self.message_id)
            && is_id(&author_id)
            && self.reply_to.as_deref().is_none_or(is_id)
            && self.created_at_ms > 0)
            .then_some(HistoryMessage {
                message_id: self.message_id,
                author_id,
                author_name: None,
                content,
                created_at_ms: self.created_at_ms,
                edited_at_ms: self.edited_at_ms,
                has_attachments: self.has_attachments.unwrap_or(false),
                forwarded: self.forwarded,
                reply_to: self.reply_to,
                truncated,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    fn own_uid() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    /// An ingest that answers every connection with `reply`.
    fn fake(dir: &tempfile::TempDir, reply: String) -> IngestClient {
        let socket = dir.path().join("ingest.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = String::new();
                let _ = BufReader::new(&mut stream).read_line(&mut request).await;
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        IngestClient::new(socket, own_uid())
    }

    fn message(id: u64, content: &str) -> String {
        let message = json!({"message": {
            "message_id": id.to_string(), "channel_id": "2", "guild_id": "1", "author_id": "31",
            "content": content, "content_truncated": false, "reply_to": null,
            "forwarded": false, "created_at_ms": 1, "edited_at_ms": null,
            "has_attachments": false,
        }});
        format!("{message}\n")
    }

    const END: &str = "{\"end\":{\"count\":1,\"complete\":true,\"undecodable\":0}}\n";

    #[tokio::test]
    async fn lists_are_checked_sorted_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let long = "n".repeat(150);
        let reply = json!({"ok": [
            {"id": "2", "name": long, "parent_id": null, "position": 2},
            {"id": "1", "name": "first", "parent_id": "9", "position": 1},
        ]});
        let client = fake(&dir, format!("{reply}\n"));
        let listed = client.channels("1").await.unwrap();
        assert_eq!(listed[0].name, "first");
        assert_eq!(listed[1].name.len(), MAX_NAME_CHARS);

        for (reply, error) in [
            (
                r#"{"error":{"code":"no_credentials"}}"#,
                IngestError::NoCredentials,
            ),
            (
                r#"{"error":{"code":"brand_new"}}"#,
                IngestError::Unavailable,
            ),
            (
                r#"{"ok":[{"id":"../1","name":"n"}]}"#,
                IngestError::Unavailable,
            ),
            ("not json", IngestError::Unavailable),
        ] {
            let client = fake(&dir, format!("{reply}\n"));
            assert_eq!(client.guilds().await, Err(error), "{reply}");
        }
    }

    #[tokio::test]
    async fn a_socket_of_another_user_gets_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = fake(&dir, "{\"ok\":[]}\n".into());
        assert_eq!(client.guilds().await, Ok(vec![]));
        client.uid += 1;
        assert_eq!(client.guilds().await, Err(IngestError::Unavailable));
    }

    #[tokio::test]
    async fn history_says_when_messages_are_missing() {
        let dir = tempfile::tempdir().unwrap();
        let read = |reply: String| {
            let client = fake(&dir, reply);
            async move {
                client
                    .history("2", 7)
                    .await
                    .map(|h| (h.messages.len(), h.complete))
            }
        };
        assert_eq!(read(message(3, "a") + END).await, Ok((1, true)));
        for end in [
            END.replace("true", "false"),
            END.replace("\"undecodable\":0", "\"undecodable\":1"),
        ] {
            assert_eq!(read(message(3, "a") + &end).await, Ok((1, false)));
        }
        let no_author = message(4, "a").replace("\"31\"", "null");
        assert_eq!(read(no_author + END).await, Ok((0, false)));
        // A failure halfway keeps what was read; one at the start is an error.
        let failure = "{\"error\":{\"code\":\"rate_limited\"}}\n";
        assert_eq!(read(message(3, "a") + failure).await, Ok((1, false)));
        assert_eq!(read(failure.into()).await, Err(IngestError::RateLimited));
        // It just stops, does not say whether it is a forward, or answers for
        // another channel.
        for reply in [
            message(3, "a"),
            message(3, "a").replace("\"forwarded\"", "\"other\"") + END,
            message(3, "a").replace("\"2\"", "\"5\"") + END,
        ] {
            assert_eq!(read(reply).await, Err(IngestError::Unavailable));
        }
        // More than the reply limit: the newest part, marked incomplete.
        let big: String = (1..=2500)
            .map(|id| message(id, &"x".repeat(4000)))
            .collect();
        let (count, complete) = read(big + END).await.unwrap();
        assert!((1500..2500).contains(&count), "{count}");
        assert!(!complete);
    }

    #[tokio::test]
    async fn a_text_too_long_for_the_app_is_cut_and_marked() {
        let dir = tempfile::tempdir().unwrap();
        // 4000 characters, twice that in UTF-16.
        let client = fake(&dir, message(3, &"\u{1F600}".repeat(4000)) + END);
        let history = client.history("2", 7).await.unwrap();
        let message = &history.messages[0];
        assert_eq!(message.content.encode_utf16().count(), MAX_CONTENT_UNITS);
        assert!(message.truncated);
    }

    /// The field names a type is deserialized with.
    fn fields<T: DeserializeOwned>() -> Vec<&'static str> {
        struct Probe<'a>(&'a mut Vec<&'static str>);
        impl<'de> serde::Deserializer<'de> for Probe<'_> {
            type Error = serde::de::value::Error;
            fn deserialize_any<V: serde::de::Visitor<'de>>(
                self,
                _: V,
            ) -> Result<V::Value, Self::Error> {
                Err(serde::de::Error::custom("not a struct"))
            }
            fn deserialize_struct<V: serde::de::Visitor<'de>>(
                self,
                _: &'static str,
                fields: &'static [&'static str],
                _: V,
            ) -> Result<V::Value, Self::Error> {
                self.0.extend(fields);
                Err(serde::de::Error::custom("seen"))
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes
                byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map enum
                identifier ignored_any
            }
        }
        let mut found = Vec::new();
        let _ = T::deserialize(Probe(&mut found));
        found
    }

    /// Every field of the ingest's `value` is used by Core's `T` or listed
    /// here as ignored, and `T` expects nothing else.
    fn same_fields<T: DeserializeOwned>(value: impl Serialize, ignored: &[&str]) {
        let value = serde_json::to_value(value).unwrap();
        let mut real: Vec<&str> = value.as_object().unwrap().keys().map(|k| &**k).collect();
        let mut known = [fields::<T>(), ignored.to_vec()].concat();
        real.sort_unstable();
        known.sort_unstable();
        assert_eq!(real, known);
    }

    #[test]
    fn the_wire_types_are_those_of_the_ingest() {
        use jarvis_signal_ingest as real;
        let id = |id: &str| real::Snowflake::try_from(id.to_owned()).unwrap();
        same_fields::<WireMessage>(real_message(), &["guild_id"]);
        same_fields::<End>(REAL_END, &["count"]);
        let guild = real::Guild {
            id: id("1"),
            name: "n".into(),
        };
        let channel = real::GuildChannel {
            id: id("2"),
            name: "n".into(),
            parent_id: None,
            position: 1,
        };
        same_fields::<Named>(channel, &["parent_id"]);
        // A server has no position.
        let guild = serde_json::to_value(guild).unwrap();
        assert_eq!(guild, json!({"id": "1", "name": "n"}));

        same_fields::<Status>(
            real::gateway::Shared::new(None, vec![], "/".into(), false).status(),
            &[
                "version",
                "connected_since_ms",
                "last_disconnect",
                "last_close_code",
            ],
        );
        same_fields::<Followed>(
            real::Channel {
                guild_id: id("1"),
                channel_id: id("2"),
            },
            &[],
        );
        let reply = real::SubscribeReply {
            instance_id: Uuid::nil(),
            next_seq: 1,
        };
        same_fields::<SubscribeReply>(reply, &[]);
        same_fields::<SetReply>(real::ChannelsReply { channels: vec![] }, &[]);
        let gap = |reason, channel_id| real::Gap {
            seq: 7,
            reason,
            channel_id,
        };
        same_fields::<WireGap>(gap(real::GapReason::Overflow, None), &[]);
        // `Event` is flattened, so its own fields are compared by hand.
        let event = real::Event {
            seq: 7,
            kind: real::EventKind::Update,
            backfilled: true,
            message: real_message(),
        };
        let event = serde_json::to_value(event).unwrap();
        let message = serde_json::to_value(real_message()).unwrap();
        let own = event.as_object().unwrap().keys();
        let own: Vec<_> = own.filter(|key| message.get(*key).is_none()).collect();
        assert_eq!(own, ["backfilled", "kind", "seq"]);

        // Which gaps count for one channel only. No wildcard here either.
        for reason in [
            real::GapReason::Restarted,
            real::GapReason::Overflow,
            real::GapReason::SessionLost,
            real::GapReason::BackfillIncomplete,
            real::GapReason::Undecodable,
        ] {
            let one = match reason {
                real::GapReason::Restarted
                | real::GapReason::Overflow
                | real::GapReason::SessionLost => None,
                real::GapReason::BackfillIncomplete | real::GapReason::Undecodable => Some("2"),
            };
            let sent = serde_json::to_value(gap(reason, Some(id("2")))).unwrap();
            let read: WireGap = serde_json::from_value(sent).unwrap();
            assert_eq!(read.only_in(), one, "{reason:?}");
        }

        // No wildcard: a new code has to be placed here.
        let core = |error| match error {
            real::IngestError::Busy => IngestError::Busy,
            real::IngestError::Timeout => IngestError::Timeout,
            real::IngestError::NoCredentials => IngestError::NoCredentials,
            real::IngestError::SessionRefused => IngestError::SessionRefused,
            real::IngestError::Forbidden => IngestError::Forbidden,
            real::IngestError::NotFound => IngestError::NotFound,
            real::IngestError::RateLimited => IngestError::RateLimited,
            real::IngestError::InvalidRequest
            | real::IngestError::PeerNotAllowed
            | real::IngestError::Unavailable
            | real::IngestError::BadResponse
            | real::IngestError::StateUnavailable => IngestError::Unavailable,
        };
        for error in [
            real::IngestError::InvalidRequest,
            real::IngestError::Busy,
            real::IngestError::Timeout,
            real::IngestError::PeerNotAllowed,
            real::IngestError::NoCredentials,
            real::IngestError::SessionRefused,
            real::IngestError::Forbidden,
            real::IngestError::NotFound,
            real::IngestError::RateLimited,
            real::IngestError::Unavailable,
            real::IngestError::BadResponse,
            real::IngestError::StateUnavailable,
        ] {
            let sent = serde_json::to_value(error).unwrap();
            let read: IngestError = serde_json::from_value(sent).unwrap();
            assert_eq!(read, core(error), "{error:?}");
        }
    }

    const REAL_END: jarvis_signal_ingest::HistoryEnd = jarvis_signal_ingest::HistoryEnd {
        count: 1,
        complete: true,
        undecodable: 0,
    };

    fn real_message() -> jarvis_signal_ingest::Message {
        let id = |id: u64| jarvis_signal_ingest::Snowflake::try_from(id.to_string()).unwrap();
        jarvis_signal_ingest::Message {
            message_id: id(3),
            channel_id: id(2),
            guild_id: id(1),
            author_id: Some(id(31)),
            content: Some("text".into()),
            content_truncated: true,
            reply_to: Some(id(1)),
            forwarded: true,
            created_at_ms: 5,
            edited_at_ms: Some(6),
            has_attachments: Some(true),
        }
    }

    /// Core's requests are read, and its answers written, by the ingest's own
    /// types.
    #[tokio::test]
    async fn core_and_the_ingest_understand_each_other() {
        use jarvis_signal_ingest::{Guild, GuildChannel, Line, Request};
        fn lines<T: Serialize>(lines: Vec<Line<T>>) -> String {
            lines
                .iter()
                .map(|line| serde_json::to_string(line).unwrap() + "\n")
                .collect()
        }
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ingest.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut line = String::new();
                let _ = BufReader::new(&mut stream).read_line(&mut line).await;
                let id = |id: u64| jarvis_signal_ingest::Snowflake::try_from(id.to_string());
                let reply = match serde_json::from_str(&line).unwrap() {
                    Request::ListGuilds {} => lines(vec![Line::Ok(vec![Guild {
                        id: id(1).unwrap(),
                        name: "server".into(),
                    }])]),
                    Request::ListChannels { guild_id } => {
                        lines(vec![Line::Ok(vec![GuildChannel {
                            id: guild_id,
                            name: "channel".into(),
                            parent_id: Some(id(9).unwrap()),
                            position: 1,
                        }])])
                    }
                    Request::History {
                        days: 7,
                        limit: 5000,
                        ..
                    } => lines(vec![
                        Line::<()>::Message(real_message()),
                        Line::End(REAL_END),
                    ]),
                    other => panic!("unexpected {other:?}"),
                };
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        let client = IngestClient::new(socket, own_uid());
        assert_eq!(client.guilds().await.unwrap()[0].name, "server");
        assert_eq!(client.channels("8").await.unwrap()[0].id, "8");
        let history = client.history("2", 7).await.unwrap();
        assert!(history.complete);
        let message = &history.messages[0];
        assert!(message.truncated);
        assert_eq!(message.reply_to.as_deref(), Some("1"));
        assert_eq!(
            serde_json::to_value(message).unwrap(),
            json!({
                "message_id": "3", "author_id": "31", "author_name": null, "content": "text",
                "created_at_ms": 5, "edited_at_ms": 6, "has_attachments": true,
                "forwarded": true,
            })
        );
    }

    /// Against the ingest's real server, without Discord behind it.
    #[tokio::test]
    async fn the_live_stream_is_followed_and_resumed() {
        use jarvis_signal_ingest::{gateway::Shared, server, EventKind as Kind, GapReason};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("ingest.sock");
        let shared = Shared::new(None, vec![], dir.path().into(), false);
        let shared = std::sync::Arc::new(shared);
        tokio::spawn(server::serve(
            server::bind(&socket).unwrap(),
            shared.clone(),
            own_uid(),
            std::future::pending(),
        ));
        let client = IngestClient::new(socket, own_uid());
        let limit = Duration::from_secs(5);

        let list = BTreeSet::from([Followed {
            guild_id: "1".into(),
            channel_id: "2".into(),
        }]);
        client.set_channels(&list, limit).await.unwrap();
        let status = client.status(limit).await.unwrap();
        assert_eq!(status.channels, Vec::from_iter(list));
        assert_eq!(
            (status.instance_id, status.next_seq),
            (shared.hub.instance_id, 1)
        );

        let mut stream = client.subscribe(None).await.unwrap();
        assert_eq!(stream.instance_id, status.instance_id);
        // A cancelled wait loses nothing.
        let wait = timeout(Duration::from_millis(20), stream.next()).await;
        assert!(wait.is_err());
        shared.hub.publish(Kind::Create, true, real_message());
        let Ok(Streamed::Event(event)) = stream.next().await else {
            panic!("no event");
        };
        assert_eq!((event.seq, event.kind), (1, EventKind::Create));
        assert!(event.backfilled && event.message.forwarded);
        // Its place is free once the first one is gone.
        assert!(matches!(
            client.subscribe(None).await.map(drop),
            Err(IngestError::Busy)
        ));
        drop(stream);

        let channel = real_message().channel_id;
        shared.hub.gap(GapReason::Undecodable, channel);
        let position = Some((status.instance_id, 1));
        let mut stream = loop {
            match client.subscribe(position).await {
                Err(IngestError::Busy) => tokio::task::yield_now().await,
                other => break other.unwrap(),
            }
        };
        let Ok(Streamed::Gap(gap)) = stream.next().await else {
            panic!("no gap");
        };
        assert_eq!((gap.seq, gap.only_in()), (2, Some("2")));
    }

    /// The reader stops waiting halfway a line when the channels change.
    #[tokio::test]
    async fn a_cancelled_wait_keeps_half_a_line() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut stream = Subscription {
            next_seq: 1,
            instance_id: Uuid::nil(),
            lines: Lines {
                reader: BufReader::new(ours.take(MAX_REPLY_BYTES)),
                line: Vec::new(),
            },
        };
        theirs.write_all(b"{\"ping\":{\"st").await.unwrap();
        let wait = timeout(Duration::from_millis(20), stream.next()).await;
        assert!(wait.is_err());
        theirs.write_all(b"ate\":\"idle\"}}\n").await.unwrap();
        assert!(matches!(stream.next().await, Ok(Streamed::Ping)));
    }
}
