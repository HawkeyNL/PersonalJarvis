//! Discord over HTTP: GET-only REST calls and the gateway upgrade. This is
//! the only place that holds the token and the only place with a host name.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use reqwest::{
    header::{HeaderMap, HeaderValue, AUTHORIZATION, CONNECTION, RETRY_AFTER, UPGRADE},
    StatusCode, Url,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::value::RawValue;
use tokio::{sync::Mutex, time::Instant};
use tokio_tungstenite::{
    tungstenite::{
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, WebSocketConfig},
    },
    WebSocketStream,
};
use zeroize::Zeroizing;

use crate::{
    creds::Token, Channel, Guild, GuildChannel, IngestError, Message, Snowflake, MAX_CONTENT_CHARS,
};

const API: &str = "https://discord.com/api/v9";
const GATEWAY: &str = "https://gateway.discord.gg";
/// The API version user accounts are reported to use. Unverified.
const GATEWAY_QUERY: &str = "/?v=9&encoding=json";
/// READY for an account in many servers is several MB; more than this ends
/// the connection.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const ATTEMPTS: u32 = 3;
/// A longer rate limit fails the request instead of holding it.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);
const DEFAULT_RATE_LIMIT_WAIT: Duration = Duration::from_secs(5);
/// Messages per REST page (Discord's maximum).
pub const PAGE: u32 = 100;
const MAX_NAME_CHARS: usize = 100;
const MAX_LISTED: usize = 1000;
/// "You need to verify your account in order to perform this action."
const CODE_VERIFICATION_REQUIRED: u64 = 40002;

pub type Socket = WebSocketStream<reqwest::Upgraded>;

pub enum ConnectError {
    /// 401 or 403: Discord does not want this client. Never retried.
    Refused,
    /// With the wait Discord asked for, if any.
    Failed(Option<Duration>),
}

pub struct Discord {
    http: reqwest::Client,
    pub(crate) api: String,
    pub(crate) gateway: String,
    token: Token,
    /// Serializes REST calls and holds the earliest time for the next one.
    next_request: Mutex<Instant>,
    refused: AtomicBool,
    /// One second; every backoff and pacing wait is a multiple. Tests shrink it.
    pub(crate) unit: Duration,
}

impl Discord {
    pub fn new(token: Token) -> Result<Self, String> {
        Self::build(
            token,
            API.into(),
            GATEWAY.into(),
            true,
            Duration::from_secs(1),
        )
    }

    /// HTTPS only, verified TLS (rustls), no redirects, no proxy. HTTP/1.1,
    /// because the gateway upgrade needs it. The client names itself and
    /// imitates no browser or official client.
    pub(crate) fn build(
        token: Token,
        api: String,
        gateway: String,
        https_only: bool,
        unit: Duration,
    ) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .https_only(https_only)
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("jarvis-signal-ingest/", env!("CARGO_PKG_VERSION")))
            .no_proxy()
            .build()
            .map_err(|_| "HTTP client setup failed")?;
        Ok(Self {
            http,
            api,
            gateway,
            token,
            next_request: Mutex::new(Instant::now()),
            refused: AtomicBool::new(false),
            unit,
        })
    }

    /// Set once Discord refuses the session, over the gateway or REST. Every
    /// later call fails locally until the service restarts.
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }

    pub fn refuse(&self) {
        if !self.refused.swap(true, Ordering::Relaxed) {
            tracing::error!("Discord refused the session; nothing more is sent until a restart");
        }
    }

    /// IDENTIFY with the client's own name. No intents and no capabilities:
    /// they are bot and official-client features (unverified for accounts).
    pub(crate) fn identify_frame(&self) -> Zeroizing<String> {
        Zeroizing::new(format!(
            r#"{{"op":2,"d":{{"token":"{}","properties":{{"os":"linux","browser":"jarvis-signal-ingest","device":"jarvis-signal-ingest"}},"compress":false}}}}"#,
            self.token.expose()
        ))
    }

    pub(crate) fn resume_frame(&self, session_id: &str, seq: u64) -> Zeroizing<String> {
        let session_id = serde_json::Value::from(session_id);
        Zeroizing::new(format!(
            r#"{{"op":6,"d":{{"token":"{}","session_id":{session_id},"seq":{seq}}}}}"#,
            self.token.expose()
        ))
    }

    /// Open the gateway WebSocket. `resume_url` comes from READY and is used
    /// only when it is a plain Discord gateway host.
    pub async fn connect(&self, resume_url: Option<&str>) -> Result<Socket, ConnectError> {
        let base = resume_url.and_then(gateway_base);
        let url = format!("{}{GATEWAY_QUERY}", base.as_ref().unwrap_or(&self.gateway));
        let key = generate_key();
        let request = self
            .http
            .get(url)
            .header(CONNECTION, "Upgrade")
            .header(UPGRADE, "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", &key)
            .send();
        let response = tokio::time::timeout(REQUEST_TIMEOUT, request)
            .await
            .map_err(|_| ConnectError::Failed(None))?
            .map_err(|_| ConnectError::Failed(None))?;
        let status = response.status();
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(ConnectError::Refused);
        }
        let accept = response.headers().get("Sec-WebSocket-Accept");
        if status != StatusCode::SWITCHING_PROTOCOLS
            || accept.map(HeaderValue::as_bytes)
                != Some(derive_accept_key(key.as_bytes()).as_bytes())
        {
            tracing::warn!(status = status.as_u16(), "gateway upgrade failed");
            let wait = header_seconds(response.headers(), RETRY_AFTER.as_str());
            let limited = status == StatusCode::TOO_MANY_REQUESTS;
            return Err(ConnectError::Failed(
                wait.or(limited.then_some(DEFAULT_RATE_LIMIT_WAIT)),
            ));
        }
        let stream = response
            .upgrade()
            .await
            .map_err(|_| ConnectError::Failed(None))?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME_BYTES))
            .max_frame_size(Some(MAX_FRAME_BYTES));
        Ok(WebSocketStream::from_raw_socket(stream, Role::Client, Some(config)).await)
    }

    /// The servers the account is in.
    pub async fn guilds(&self) -> Result<Vec<Guild>, IngestError> {
        // An account can join at most 200 servers, so one page is all.
        let mut guilds: Vec<Guild> = self.get("/users/@me/guilds?limit=200").await?;
        guilds.truncate(MAX_LISTED);
        for guild in &mut guilds {
            guild.name = clip(std::mem::take(&mut guild.name), MAX_NAME_CHARS).0;
        }
        Ok(guilds)
    }

    /// Text and announcement channels of one server. Discord may also list
    /// channels the account cannot read.
    pub async fn channels(&self, guild: Snowflake) -> Result<Vec<GuildChannel>, IngestError> {
        let raw: Vec<RawChannel> = self.get(&format!("/guilds/{guild}/channels")).await?;
        Ok(raw
            .into_iter()
            .filter(|channel| matches!(channel.kind, 0 | 5))
            .take(MAX_LISTED)
            .map(|channel| GuildChannel {
                id: channel.id,
                name: clip(channel.name.unwrap_or_default(), MAX_NAME_CHARS).0,
                parent_id: channel.parent_id,
                position: channel.position.unwrap_or(0),
            })
            .collect())
    }

    /// The channel with its server. A direct message has none and is
    /// `NotFound`: private conversations are never read.
    pub async fn guild_channel(&self, channel_id: Snowflake) -> Result<Channel, IngestError> {
        let raw: RawChannel = self.get(&format!("/channels/{channel_id}")).await?;
        Ok(Channel {
            guild_id: raw.guild_id.ok_or(IngestError::NotFound)?,
            channel_id,
        })
    }

    /// One page before or after a message id.
    pub async fn messages(
        &self,
        channel: Channel,
        bound: Option<(&'static str, Snowflake)>,
        limit: u32,
    ) -> Result<Page, IngestError> {
        let mut path = format!("/channels/{}/messages?limit={limit}", channel.channel_id);
        if let Some((side, id)) = bound {
            path.push_str(&format!("&{side}={id}"));
        }
        let raw: Vec<Box<RawValue>> = self.get(&path).await?;
        let mut page = Page {
            read: raw.len() as u32,
            range: None,
            undecodable: 0,
            messages: Vec::new(),
        };
        for element in &raw {
            #[derive(Deserialize)]
            struct Id {
                id: Snowflake,
            }
            if let Ok(Id { id }) = serde_json::from_str(element.get()) {
                let (oldest, newest) = page.range.unwrap_or((id, id));
                page.range = Some((oldest.min(id), newest.max(id)));
            }
            match serde_json::from_str::<RawMessage>(element.get()) {
                Ok(message) if message.ordinary() => {
                    page.messages.push(message.into_message(channel));
                }
                Ok(_) => {}
                Err(_) => page.undecodable += 1,
            }
        }
        if page.read > 0 && page.range.is_none() {
            return Err(IngestError::BadResponse);
        }
        page.messages.sort_by_key(|m| m.message_id);
        Ok(page)
    }

    /// GET with pacing, bounded retries and Discord's rate limits. The lock
    /// is held throughout: a limit on one call pauses all of them.
    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, IngestError> {
        let mut next = self.next_request.lock().await;
        let mut error = IngestError::Unavailable;
        for attempt in 0..ATTEMPTS {
            if self.refused() {
                return Err(IngestError::SessionRefused);
            }
            if next.saturating_duration_since(Instant::now()) > MAX_RATE_LIMIT_WAIT {
                return Err(IngestError::RateLimited);
            }
            tokio::time::sleep_until(*next).await;
            *next = Instant::now() + self.unit / 2;
            let mut token =
                HeaderValue::from_str(self.token.expose()).map_err(|_| IngestError::Unavailable)?;
            token.set_sensitive(true);
            let sent = self
                .http
                .get(format!("{}{path}", self.api))
                .header(AUTHORIZATION, token)
                .timeout(REQUEST_TIMEOUT)
                .send()
                .await;
            let response = match sent {
                Ok(response) => response,
                Err(failure) => {
                    let timeout = failure.is_timeout();
                    tracing::warn!(timeout, "Discord request failed");
                    *next = Instant::now() + self.unit * 2u32.pow(attempt);
                    continue;
                }
            };
            let status = response.status();
            if !status.is_success() {
                tracing::warn!(status = status.as_u16(), "Discord request refused");
            }
            match status {
                StatusCode::OK => {
                    if header_seconds(response.headers(), "x-ratelimit-remaining")
                        == Some(Duration::ZERO)
                    {
                        let reset = header_seconds(response.headers(), "x-ratelimit-reset-after");
                        *next = (*next).max(Instant::now() + reset.unwrap_or_default());
                    }
                    let body = read_body(response).await?;
                    return serde_json::from_slice(&body).map_err(|_| IngestError::BadResponse);
                }
                StatusCode::TOO_MANY_REQUESTS => {
                    let wait = header_seconds(response.headers(), RETRY_AFTER.as_str())
                        .unwrap_or(DEFAULT_RATE_LIMIT_WAIT);
                    *next = (*next).max(Instant::now() + wait);
                    error = IngestError::RateLimited;
                }
                StatusCode::UNAUTHORIZED => {
                    self.refuse();
                    return Err(IngestError::SessionRefused);
                }
                StatusCode::FORBIDDEN => {
                    #[derive(Deserialize)]
                    struct Code {
                        code: u64,
                    }
                    let body = read_body(response).await?;
                    let code = serde_json::from_slice::<Code>(&body).map(|c| c.code);
                    if matches!(code, Ok(CODE_VERIFICATION_REQUIRED)) {
                        self.refuse();
                        return Err(IngestError::SessionRefused);
                    }
                    return Err(IngestError::Forbidden);
                }
                StatusCode::NOT_FOUND => return Err(IngestError::NotFound),
                status if status.is_server_error() => {
                    *next = Instant::now() + self.unit * 2u32.pow(attempt);
                    error = IngestError::Unavailable;
                }
                _ => return Err(IngestError::BadResponse),
            }
        }
        Err(error)
    }
}

/// One REST page. A malformed message is counted, never a reason to lose the
/// others.
pub struct Page {
    /// Everything Discord returned, used or not.
    pub read: u32,
    /// Oldest and newest id; `None` only for an empty page.
    pub range: Option<(Snowflake, Snowflake)>,
    pub undecodable: u32,
    /// Ordinary messages and replies, oldest first.
    pub messages: Vec<Message>,
}

/// `https://<host>` for a `wss://<host>.discord.gg` URL and nothing else:
/// the token is sent to this host.
pub(crate) fn gateway_base(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    (url.scheme() == "wss"
        && host.ends_with(".discord.gg")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| format!("https://{host}"))
}

/// A number of seconds, at most a day. Negative or not a number: `None`.
pub(crate) fn header_seconds(headers: &HeaderMap, name: &str) -> Option<Duration> {
    let seconds: f64 = headers.get(name)?.to_str().ok()?.trim().parse().ok()?;
    let seconds = Some(seconds).filter(|s| !s.is_nan())?.min(86_400.0);
    Duration::try_from_secs_f64(seconds).ok()
}

/// Limit while reading, not after.
async fn read_body(mut response: reqwest::Response) -> Result<Vec<u8>, IngestError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| IngestError::Unavailable)?
    {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(IngestError::BadResponse);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The first `max` characters, and whether anything was cut.
fn clip(mut text: String, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((end, _)) => {
            text.truncate(end);
            (text, true)
        }
        None => (text, false),
    }
}

#[derive(Deserialize)]
struct RawChannel {
    id: Snowflake,
    #[serde(rename = "type")]
    kind: u64,
    guild_id: Option<Snowflake>,
    name: Option<String>,
    parent_id: Option<Snowflake>,
    position: Option<i64>,
}

/// The message fields that are used; `MESSAGE_UPDATE` may leave out any but
/// the ids.
#[derive(Deserialize)]
pub(crate) struct RawMessage {
    id: Snowflake,
    #[serde(rename = "type")]
    kind: Option<u64>,
    author: Option<RawAuthor>,
    pub(crate) content: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub(crate) edited_timestamp: Option<time::OffsetDateTime>,
    message_reference: Option<RawReference>,
    attachments: Option<Vec<serde::de::IgnoredAny>>,
}

#[derive(Deserialize)]
struct RawAuthor {
    id: Snowflake,
}

#[derive(Deserialize)]
struct RawReference {
    #[serde(rename = "type")]
    kind: Option<u64>,
    message_id: Option<Snowflake>,
}

const MESSAGE_TYPE_REPLY: u64 = 19;

impl RawMessage {
    /// A normal message or a reply, not a join, pin or other notice. A partial
    /// update may leave the type out.
    pub(crate) fn ordinary(&self) -> bool {
        matches!(self.kind, None | Some(0 | MESSAGE_TYPE_REPLY))
    }

    pub(crate) fn into_message(self, channel: Channel) -> Message {
        // Reference type 0 is a reply, 1 a forward.
        let forwarded = self
            .message_reference
            .as_ref()
            .is_some_and(|reference| reference.kind == Some(1));
        let reply = self.kind.is_none_or(|kind| kind == MESSAGE_TYPE_REPLY);
        let reply_to = self
            .message_reference
            .filter(|reference| reply && reference.kind.unwrap_or(0) == 0)
            .and_then(|reference| reference.message_id);
        let (content, content_truncated) =
            clip(self.content.unwrap_or_default(), MAX_CONTENT_CHARS);
        Message {
            message_id: self.id,
            channel_id: channel.channel_id,
            guild_id: channel.guild_id,
            author_id: self.author.map(|author| author.id),
            content: Some(content),
            content_truncated,
            reply_to,
            forwarded,
            created_at_ms: self.id.created_at_ms(),
            edited_at_ms: self
                .edited_timestamp
                .map(|at| (at.unix_timestamp_nanos() / 1_000_000) as i64),
            has_attachments: self.attachments.map(|list| !list.is_empty()),
        }
    }
}
