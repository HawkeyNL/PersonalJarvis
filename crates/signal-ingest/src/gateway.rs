//! The gateway client: one connection at a time, resumed when possible,
//! backed off when not, and stopped for good when Discord refuses it.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use tokio::{sync::watch, task::AbortHandle, time::Instant};
use tokio_tungstenite::tungstenite::{self, error::ProtocolError, Message as Frame};

use crate::{
    discord::{ConnectError, Discord, RawMessage, Socket, PAGE},
    hub::Hub,
    now_ms, Channel, Disconnect, EventKind, GapReason, IngestError, Issue, Message, Snowflake,
    State, StatusReply,
};

const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// In [`Discord::unit`]s (seconds).
const HANDSHAKE_UNITS: u32 = 30;
const MAX_BACKOFF_UNITS: u32 = 300;
/// A connection that lived this long clears the backoff. Together with the
/// maximum backoff this keeps the client far below Discord's 1000 IDENTIFYs
/// a day.
const STABLE_UNITS: u32 = 300;
/// IDENTIFYs in a row answered with INVALID_SESSION before giving up.
const MAX_INVALID_SESSIONS: u32 = 5;
/// 500 messages per channel and reconnect.
const BACKFILL_PAGES: u32 = 5;

/// Everything the socket server and the gateway task share.
pub struct Shared {
    /// `None` without a usable token: no connection is ever made.
    pub discord: Option<Discord>,
    pub hub: Hub,
    /// The allowlist.
    pub channels: watch::Sender<Vec<Channel>>,
    pub state_dir: PathBuf,
    /// Serializes allowlist writes.
    pub saving: tokio::sync::Mutex<()>,
    pub state_reset: bool,
    cursors: Mutex<HashMap<Channel, Cursor>>,
    link: Mutex<Link>,
}

/// Where a channel's backfill starts.
struct Cursor {
    /// Newest message seen, or the moment the channel was added.
    seen: Snowflake,
    /// Start of a backfill that has not finished.
    pending: Option<Snowflake>,
}

struct Link {
    state: State,
    connected_since_ms: Option<i64>,
    last_disconnect: Option<Disconnect>,
    last_close_code: Option<u16>,
    subscription_refused: bool,
}

impl Shared {
    pub fn new(
        discord: Option<Discord>,
        channels: Vec<Channel>,
        state_dir: PathBuf,
        state_reset: bool,
    ) -> Self {
        let shared = Self {
            discord,
            hub: Hub::default(),
            channels: watch::Sender::new(Vec::new()),
            state_dir,
            saving: tokio::sync::Mutex::new(()),
            state_reset,
            cursors: Mutex::default(),
            link: Mutex::new(Link {
                state: State::Idle,
                connected_since_ms: None,
                last_disconnect: None,
                last_close_code: None,
                subscription_refused: false,
            }),
        };
        shared.set_channels(channels);
        shared
    }

    /// Apply a new allowlist. Channels that stay keep their backfill cursor.
    pub fn set_channels(&self, channels: Vec<Channel>) {
        let mut cursors = self.cursors();
        cursors.retain(|channel, _| channels.contains(channel));
        for channel in &channels {
            cursors.entry(*channel).or_insert_with(|| Cursor {
                seen: Snowflake::now(),
                pending: None,
            });
        }
        drop(cursors);
        self.channels.send_replace(channels);
    }

    fn cursors(&self) -> MutexGuard<'_, HashMap<Channel, Cursor>> {
        self.cursors.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn seen(&self, channel: Channel, id: Snowflake) {
        if let Some(cursor) = self.cursors().get_mut(&channel) {
            cursor.seen = cursor.seen.max(id);
        }
    }

    fn link(&self) -> MutexGuard<'_, Link> {
        self.link.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_state(&self, state: State) {
        let mut link = self.link();
        link.state = state;
        link.connected_since_ms = (state == State::Connected).then(now_ms);
    }

    pub fn status(&self) -> StatusReply {
        let refused = self.discord.as_ref().is_some_and(Discord::refused);
        let link = self.link();
        let state = match &self.discord {
            None => State::NoCredentials,
            Some(_) if refused => State::Stopped,
            Some(_) => link.state,
        };
        let issues = [
            (self.discord.is_none(), Issue::NoCredentials),
            (refused, Issue::SessionRefused),
            (self.state_reset, Issue::StateReset),
            (link.subscription_refused, Issue::SubscriptionRefused),
        ];
        StatusReply {
            version: env!("CARGO_PKG_VERSION").into(),
            instance_id: self.hub.instance_id,
            state,
            issues: issues
                .into_iter()
                .filter_map(|(set, issue)| set.then_some(issue))
                .collect(),
            channels: self.channels.borrow().clone(),
            next_seq: self.hub.next_seq(),
            connected_since_ms: link.connected_since_ms,
            last_disconnect: link.last_disconnect,
            last_close_code: link.last_close_code,
        }
    }

    /// Fetch what was missed before the current session. Gives up with a gap
    /// marker; it never blocks the gateway.
    // ponytail: only new messages are fetched. Edits and deletes missed while
    // disconnected stay unknown; compare with History if that ever matters.
    async fn backfill(&self, discord: &Discord, channel: Channel, from: Snowflake) {
        let fetch = async {
            // REST messages carry no server id, so check it here.
            if discord.guild_channel(channel.channel_id).await? != channel {
                return Err(IngestError::NotFound);
            }
            let mut after = from;
            for _ in 0..BACKFILL_PAGES {
                let page = discord
                    .messages(channel, Some(("after", after)), PAGE)
                    .await?;
                if page.undecodable > 0 {
                    self.hub.gap(GapReason::Undecodable, channel.channel_id);
                }
                for message in page.messages {
                    if !self.channels.borrow().contains(&channel) {
                        return Ok(true);
                    }
                    self.hub.publish(EventKind::Create, true, message);
                }
                if let Some((_, newest)) = page.range {
                    after = after.max(newest);
                    self.seen(channel, after);
                }
                if page.read < PAGE {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let outcome = fetch.await;
        if !matches!(outcome, Ok(true)) {
            tracing::warn!(error = ?outcome.err(), "backfill incomplete");
            self.hub
                .gap(GapReason::BackfillIncomplete, channel.channel_id);
        }
        if let Some(cursor) = self.cursors().get_mut(&channel) {
            cursor.pending = None;
        }
    }
}

/// How a connection ended.
enum End {
    /// Never reconnect.
    Stop,
    Retry(Disconnect),
}

/// What RESUME needs. Dropped whenever the session is gone.
struct Session {
    id: String,
    resume_url: Option<String>,
}

/// Run until Discord refuses the session.
pub async fn run(shared: Arc<Shared>) {
    let Some(discord) = &shared.discord else {
        return;
    };
    let mut client = Client {
        shared: &shared,
        discord,
        channels: shared.channels.subscribe(),
        session: None,
        seq: None,
        invalid_sessions: 0,
        had_session: false,
        retry_after: Duration::ZERO,
        backfill: None,
    };
    let mut failures = 0;
    loop {
        if discord.refused() {
            return;
        }
        if client.channels.borrow_and_update().is_empty() {
            shared.set_state(State::Idle);
            if client.channels.changed().await.is_err() {
                return;
            }
            continue;
        }
        shared.set_state(State::Connecting);
        let started = Instant::now();
        let end = client.connection().await;
        let reason = match end {
            End::Stop => Disconnect::SessionRefused,
            End::Retry(reason) => reason,
        };
        shared.link().last_disconnect = Some(reason);
        if matches!(end, End::Stop) {
            discord.refuse();
            shared.set_state(State::Stopped);
            return;
        }
        if started.elapsed() >= discord.unit * STABLE_UNITS {
            failures = 0;
        }
        failures += 1;
        let delay = backoff(discord.unit, failures).max(std::mem::take(&mut client.retry_after));
        tracing::info!(
            ?reason,
            delay_ms = delay.as_millis() as u64,
            "gateway disconnected"
        );
        shared.set_state(State::BackingOff);
        tokio::time::sleep(delay).await;
    }
}

/// 2, 4, 8 ... 300 seconds, randomly shortened by up to half.
fn backoff(unit: Duration, failures: u32) -> Duration {
    let units = 2u32.saturating_pow(failures.min(16)).min(MAX_BACKOFF_UNITS);
    (unit * units).mul_f64(rand::thread_rng().gen_range(0.5..=1.0))
}

#[derive(Deserialize)]
struct Envelope<'a> {
    op: u64,
    #[serde(borrow)]
    d: Option<&'a RawValue>,
    s: Option<u64>,
    t: Option<String>,
}

#[derive(Deserialize)]
struct Hello {
    heartbeat_interval: u64,
}

#[derive(Deserialize)]
struct Ready {
    session_id: String,
    resume_gateway_url: Option<String>,
}

/// The only fields read of a message before the allowlist check.
#[derive(Deserialize)]
struct Route {
    guild_id: Option<Snowflake>,
    channel_id: Snowflake,
}

struct Client<'a> {
    shared: &'a Arc<Shared>,
    discord: &'a Discord,
    channels: watch::Receiver<Vec<Channel>>,
    session: Option<Session>,
    seq: Option<u64>,
    invalid_sessions: u32,
    /// A READY was received before, so the next one replaces a lost session.
    had_session: bool,
    /// The least time to wait before the next connection.
    retry_after: Duration,
    backfill: Option<AbortHandle>,
}

impl Client<'_> {
    /// End the connection and give up its session too.
    fn drop_session(&mut self, reason: Disconnect) -> End {
        self.session = None;
        End::Retry(reason)
    }

    async fn connection(&mut self) -> End {
        let resume_url = self.session.as_ref().and_then(|s| s.resume_url.as_deref());
        let mut socket = match self.discord.connect(resume_url).await {
            Ok(socket) => socket,
            Err(ConnectError::Refused) => return End::Stop,
            Err(ConnectError::Failed(wait)) => {
                // The next attempt uses the default host.
                if let Some(session) = &mut self.session {
                    session.resume_url = None;
                }
                return End::Retry(match wait {
                    Some(wait) => {
                        self.retry_after = wait;
                        Disconnect::RateLimited
                    }
                    None => Disconnect::ConnectFailed,
                });
            }
        };
        let handshake_deadline = Instant::now() + self.discord.unit * HANDSHAKE_UNITS;
        let hello = tokio::time::timeout_at(handshake_deadline, socket.next()).await;
        let interval = match hello {
            Err(_) => return End::Retry(Disconnect::HandshakeTimeout),
            Ok(Some(Ok(Frame::Text(text)))) => match parse_hello(&text) {
                Some(interval) => interval,
                None => return self.drop_session(Disconnect::ProtocolError),
            },
            Ok(other) => return self.closed(other),
        };
        let opening = match (&self.session, self.seq) {
            (Some(session), Some(seq)) => self.discord.resume_frame(&session.id, seq),
            _ => {
                self.session = None;
                self.seq = None;
                self.discord.identify_frame()
            }
        };
        // ponytail: tungstenite's and TLS's own buffers are not zeroized.
        if let Err(end) = self.send(&mut socket, &opening).await {
            return end;
        }
        drop(opening);

        let mut ready = false;
        let mut acked = true;
        let mut subscribed: Vec<Snowflake> = Vec::new();
        let jitter = rand::thread_rng().gen_range(0.0..1.0);
        let mut heartbeat =
            tokio::time::interval_at(Instant::now() + interval.mul_f64(jitter), interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let frame = tokio::select! {
                _ = heartbeat.tick() => {
                    if !acked {
                        return End::Retry(Disconnect::HeartbeatTimeout);
                    }
                    acked = false;
                    if let Err(end) = self.heartbeat(&mut socket).await {
                        return end;
                    }
                    continue;
                }
                () = tokio::time::sleep_until(handshake_deadline), if !ready => {
                    return self.drop_session(Disconnect::HandshakeTimeout);
                }
                _ = self.channels.changed() => {
                    if self.channels.borrow_and_update().is_empty() {
                        let _ = tokio::time::timeout(SEND_TIMEOUT, socket.close(None)).await;
                        // Ended on purpose: the next session replaces nothing.
                        self.had_session = false;
                        return self.drop_session(Disconnect::NoChannels);
                    }
                    if ready {
                        if let Err(end) = self.subscribe(&mut socket, &mut subscribed).await {
                            return end;
                        }
                    }
                    continue;
                }
                frame = socket.next() => frame,
            };
            let text = match frame {
                Some(Ok(Frame::Text(text))) => text,
                Some(Ok(Frame::Close(close))) => {
                    return self.close_code(close.map(|c| c.code.into()), !subscribed.is_empty());
                }
                // Pings are answered by tungstenite.
                Some(Ok(_)) => continue,
                other => return self.closed(other),
            };
            let Ok(envelope) = serde_json::from_str::<Envelope>(&text) else {
                return self.drop_session(Disconnect::ProtocolError);
            };
            match envelope.op {
                0 => {
                    let data = envelope.d.map_or("null", RawValue::get);
                    match envelope.t.as_deref() {
                        Some("READY") => {
                            let Ok(session) = serde_json::from_str::<Ready>(data) else {
                                return self.drop_session(Disconnect::ProtocolError);
                            };
                            self.session = Some(Session {
                                id: session.session_id,
                                resume_url: session.resume_gateway_url,
                            });
                            if std::mem::replace(&mut self.had_session, true) {
                                for channel in self.channels.borrow().iter() {
                                    self.shared
                                        .hub
                                        .gap(GapReason::SessionLost, channel.channel_id);
                                }
                            }
                            self.start_backfill();
                            ready = true;
                        }
                        Some("RESUMED") => ready = true,
                        // Before RESUMED everything is a replay.
                        Some(name) => self.message(name, data, !ready),
                        None => {}
                    }
                    // After handling, so a RESUME never skips an event.
                    self.seq = envelope.s.or(self.seq);
                    if matches!(envelope.t.as_deref(), Some("READY" | "RESUMED")) {
                        self.invalid_sessions = 0;
                        self.shared.set_state(State::Connected);
                        tracing::info!(session = envelope.t.as_deref(), "gateway connected");
                        if let Err(end) = self.subscribe(&mut socket, &mut subscribed).await {
                            return end;
                        }
                    }
                }
                1 => {
                    if let Err(end) = self.heartbeat(&mut socket).await {
                        return end;
                    }
                }
                7 => return End::Retry(Disconnect::ReconnectRequested),
                9 => {
                    let resumable = envelope.d.is_some_and(|d| d.get() == "true");
                    if self.session.is_none() {
                        self.invalid_sessions += 1;
                        if self.invalid_sessions >= MAX_INVALID_SESSIONS {
                            return End::Stop;
                        }
                    }
                    return if resumable {
                        End::Retry(Disconnect::InvalidSession)
                    } else {
                        self.drop_session(Disconnect::InvalidSession)
                    };
                }
                11 => acked = true,
                _ => {}
            }
        }
    }

    /// Every frame after HELLO goes through here: none is sent once REST has
    /// refused the session.
    async fn send(&self, socket: &mut Socket, text: &str) -> Result<(), End> {
        if self.discord.refused() {
            return Err(End::Stop);
        }
        match tokio::time::timeout(SEND_TIMEOUT, socket.send(Frame::text(text))).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(End::Retry(Disconnect::Closed)),
        }
    }

    async fn heartbeat(&self, socket: &mut Socket) -> Result<(), End> {
        self.send(socket, &json!({"op": 1, "d": self.seq}).to_string())
            .await
    }

    /// Subscribe to the guilds of allowlisted channels not yet in `done`.
    async fn subscribe(&self, socket: &mut Socket, done: &mut Vec<Snowflake>) -> Result<(), End> {
        if self.shared.link().subscription_refused {
            return Ok(());
        }
        let channels = self.channels.borrow().clone();
        for Channel { guild_id, .. } in channels {
            if !done.contains(&guild_id) {
                self.send(socket, &guild_subscription_frame(guild_id))
                    .await?;
                done.push(guild_id);
            }
        }
        Ok(())
    }

    /// The stream ended without a close frame.
    fn closed(&mut self, frame: Option<Result<Frame, tungstenite::Error>>) -> End {
        match frame {
            // RESUME would replay the same frame.
            Some(Err(tungstenite::Error::Capacity(_))) => {
                self.drop_session(Disconnect::FrameTooLarge)
            }
            // A plain connection loss is also a Protocol error here; it keeps
            // the session.
            Some(Err(tungstenite::Error::Protocol(
                ProtocolError::ResetWithoutClosingHandshake,
            ))) => End::Retry(Disconnect::Closed),
            Some(Err(tungstenite::Error::Utf8(_) | tungstenite::Error::Protocol(_))) => {
                self.drop_session(Disconnect::ProtocolError)
            }
            Some(Ok(Frame::Close(close))) => self.close_code(close.map(|c| c.code.into()), false),
            Some(Ok(_)) => self.drop_session(Disconnect::ProtocolError),
            Some(Err(_)) | None => End::Retry(Disconnect::Closed),
        }
    }

    fn close_code(&mut self, code: Option<u16>, subscribed: bool) -> End {
        tracing::warn!(code, "Discord closed the gateway connection");
        self.shared.link().last_close_code = code;
        match code {
            // Authentication failed, invalid or required sharding, invalid API
            // version, invalid or disallowed intents.
            Some(4004 | 4010..=4014) => End::Stop,
            // Unknown opcode or undecodable payload: the subscription frame is
            // the only unverified one this client sends.
            Some(4001 | 4002) if subscribed => {
                self.shared.link().subscription_refused = true;
                End::Retry(Disconnect::Closed)
            }
            // Not authenticated, invalid sequence, session timed out.
            Some(4003 | 4007 | 4009) => self.drop_session(Disconnect::Closed),
            _ => End::Retry(Disconnect::Closed),
        }
    }

    /// A new session replays nothing: fetch each channel from its last seen
    /// message, or from where an unfinished backfill started.
    fn start_backfill(&mut self) {
        if let Some(running) = self.backfill.take() {
            running.abort();
        }
        let from: Vec<(Channel, Snowflake)> = self
            .shared
            .cursors()
            .iter_mut()
            .map(|(channel, cursor)| (*channel, *cursor.pending.get_or_insert(cursor.seen)))
            .collect();
        let shared = self.shared.clone();
        let task = tokio::spawn(async move {
            let Some(discord) = &shared.discord else {
                return;
            };
            for (channel, from) in from {
                shared.backfill(discord, channel, from).await;
            }
        });
        self.backfill = Some(task.abort_handle());
    }

    /// Message events of allowlisted channels. Everything else is dropped
    /// here, before its content is even decoded, without a trace.
    fn message(&self, name: &str, data: &str, replayed: bool) {
        if !matches!(
            name,
            "MESSAGE_CREATE" | "MESSAGE_UPDATE" | "MESSAGE_DELETE" | "MESSAGE_DELETE_BULK"
        ) {
            return;
        }
        let Ok(Route {
            guild_id: Some(guild_id),
            channel_id,
        }) = serde_json::from_str(data)
        else {
            return;
        };
        let channel = Channel {
            guild_id,
            channel_id,
        };
        if !self.shared.channels.borrow().contains(&channel) {
            return;
        }
        if self.publish(name, data, channel, replayed).is_err() {
            tracing::warn!(event = name, "undecodable message event");
            self.shared.hub.gap(GapReason::Undecodable, channel_id);
        }
    }

    fn publish(
        &self,
        name: &str,
        data: &str,
        channel: Channel,
        replayed: bool,
    ) -> serde_json::Result<()> {
        #[derive(Deserialize)]
        struct Deleted {
            #[serde(alias = "id")]
            ids: OneOrMany,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum OneOrMany {
            One(Snowflake),
            Many(Vec<Snowflake>),
        }
        let hub = &self.shared.hub;
        match name {
            "MESSAGE_CREATE" => {
                let raw: RawMessage = serde_json::from_str(data)?;
                let ordinary = raw.ordinary();
                let message = raw.into_message(channel);
                self.shared.seen(channel, message.message_id);
                if ordinary {
                    hub.publish(EventKind::Create, replayed, message);
                }
            }
            "MESSAGE_UPDATE" => {
                let raw: RawMessage = serde_json::from_str(data)?;
                // A link preview or pin updates the message without editing
                // it: no content, or no edit time.
                if raw.ordinary() && raw.content.is_some() && raw.edited_timestamp.is_some() {
                    hub.publish(EventKind::Update, replayed, raw.into_message(channel));
                }
            }
            _ => {
                let ids = match serde_json::from_str::<Deleted>(data)?.ids {
                    OneOrMany::One(id) => vec![id],
                    OneOrMany::Many(ids) => ids,
                };
                for id in ids {
                    hub.publish(EventKind::Delete, replayed, deleted(id, channel));
                }
            }
        }
        Ok(())
    }
}

fn deleted(id: Snowflake, channel: Channel) -> Message {
    Message {
        message_id: id,
        channel_id: channel.channel_id,
        guild_id: channel.guild_id,
        author_id: None,
        content: None,
        content_truncated: false,
        reply_to: None,
        forwarded: false,
        created_at_ms: id.created_at_ms(),
        edited_at_ms: None,
        has_attachments: None,
    }
}

fn parse_hello(text: &str) -> Option<Duration> {
    let envelope: Envelope = serde_json::from_str(text).ok()?;
    let hello: Hello = serde_json::from_str(envelope.d?.get()).ok()?;
    (envelope.op == 10 && (1..=600_000).contains(&hello.heartbeat_interval))
        .then(|| Duration::from_millis(hello.heartbeat_interval))
}

/// ASSUMPTION, unverified: large servers deliver messages to an account only
/// after a "guild subscription" (op 14), and `typing` is the flag that covers
/// them. The frame is undocumented. It asks for no member list, activity or
/// thread. If Discord closes the connection over it, it is not sent again
/// (`subscription_refused`).
fn guild_subscription_frame(guild_id: Snowflake) -> String {
    json!({
        "op": 14,
        "d": {"guild_id": guild_id, "typing": true, "activities": false, "threads": false}
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_to_a_cap() {
        let unit = Duration::from_secs(1);
        for (failures, max) in [(1, 2), (2, 4), (5, 32), (9, 300), (1000, 300)] {
            let delay = backoff(unit, failures);
            assert!(delay <= unit * max && delay >= unit * max / 2, "{failures}");
        }
    }
}
