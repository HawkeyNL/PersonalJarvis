//! The socket: peer-uid gate, bounded framing, the fixed request dispatch and
//! one audit line per connection. Same shape as the copier broker's, plus the
//! two streaming answers (History and Subscribe).

use std::{
    fs,
    future::Future,
    io::{self, Read, Write as _},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{
        unix::{OwnedReadHalf, OwnedWriteHalf},
        UnixListener, UnixStream,
    },
    sync::Semaphore,
};
use uuid::Uuid;

use crate::{
    discord::{Discord, PAGE},
    gateway::Shared,
    now_ms, Channel, ChannelsReply, Gap, GapReason, HistoryEnd, IngestError, Line, Request,
    Snowflake, SubscribeReply, MAX_CHANNELS, MAX_HISTORY_DAYS, MAX_HISTORY_MESSAGES,
    MAX_REQUEST_BYTES,
};

/// Audit log target: never an id, a name or message text.
const AUDIT: &str = "jarvis_signal_ingest::audit";
const MAX_CONNECTIONS: usize = 8;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// A subscriber that takes no data for this long is disconnected.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Three attempts with their waits, behind another caller's.
const LIST_TIMEOUT: Duration = Duration::from_secs(180);
const HISTORY_TIMEOUT: Duration = Duration::from_secs(600);
const PING_INTERVAL: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
const BATCH: usize = 64;
const ROOT_UID: u32 = 0;
const CHANNELS_FILE: &str = "channels.json";
const MAX_CHANNELS_BYTES: u64 = 16 * 1024;

/// Core may send everything, root (diagnosis) only Status.
pub fn authorize(peer_uid: u32, core_uid: u32, request: &Request) -> Result<(), IngestError> {
    if peer_uid == core_uid || (peer_uid == ROOT_UID && matches!(request, Request::Status {})) {
        Ok(())
    } else {
        Err(IngestError::PeerNotAllowed)
    }
}

/// Bind the socket (0660; the parent directory comes from systemd), replacing
/// only a stale socket of this uid, never another file type or owner.
pub fn bind(socket: &Path) -> io::Result<UnixListener> {
    if let Ok(meta) = fs::symlink_metadata(socket) {
        if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::other("refusing unsafe existing ingest path"));
        }
        fs::remove_file(socket)?;
    }
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o660))?;
    Ok(listener)
}

/// Serve until `shutdown` resolves. Open connections end with the process:
/// the only state change is one atomic file write.
pub async fn serve(
    listener: UnixListener,
    shared: Arc<Shared>,
    core_uid: u32,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let subscriber = Arc::new(Semaphore::new(1));
    tokio::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            () = &mut shutdown => return Ok(()),
            accepted = listener.accept() => accepted?.0,
        };
        // The kernel-reported peer uid is the only authority.
        let peer_uid = stream.peer_cred().ok().map(|cred| cred.uid());
        let Some(peer_uid) = peer_uid.filter(|uid| *uid == core_uid || *uid == ROOT_UID) else {
            tracing::warn!(target: AUDIT, peer_uid, outcome = "peer_refused", "ingest request");
            continue;
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            // Best effort and non-blocking (the std socket keeps O_NONBLOCK).
            if let Ok(mut stream) = stream.into_std() {
                let _ = stream.write(&encode(&Line::<()>::Error(IngestError::Busy)));
            }
            tracing::warn!(target: AUDIT, peer_uid, outcome = "busy", "ingest request");
            continue;
        };
        let (shared, subscriber) = (shared.clone(), subscriber.clone());
        tokio::spawn(async move {
            handle(stream, &shared, &subscriber, peer_uid, core_uid).await;
            drop(permit);
        });
    }
}

/// Why an answer stopped: a code for the caller, or a caller that is gone.
enum Failure {
    Code(IngestError),
    Gone,
}

impl From<IngestError> for Failure {
    fn from(error: IngestError) -> Self {
        Self::Code(error)
    }
}

struct Out(OwnedWriteHalf);

impl Out {
    async fn line<T: Serialize>(&mut self, line: Line<T>) -> Result<(), Failure> {
        self.raw(&encode(&line)).await
    }

    async fn raw(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        match tokio::time::timeout(WRITE_TIMEOUT, self.0.write_all(bytes)).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(Failure::Gone),
        }
    }
}

fn encode<T: Serialize>(line: &Line<T>) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(line).expect("plain data serializes");
    bytes.push(b'\n');
    bytes
}

async fn handle(
    stream: UnixStream,
    shared: &Shared,
    subscriber: &Semaphore,
    peer_uid: u32,
    core_uid: u32,
) {
    let started = Instant::now();
    let (mut read, write) = stream.into_split();
    let mut out = Out(write);
    let request = read_request(&mut read).await;
    let kind = request.as_ref().map_or("invalid", Request::kind);
    let result = match request {
        Ok(request) => match authorize(peer_uid, core_uid, &request) {
            Ok(()) => answer(request, shared, subscriber, read, &mut out).await,
            Err(error) => Err(error.into()),
        },
        Err(error) => Err(error.into()),
    };
    let outcome = match result {
        Ok(()) => "ok".to_string(),
        Err(Failure::Gone) => "peer_gone".to_string(),
        Err(Failure::Code(error)) => {
            let _ = out.line(Line::<()>::Error(error)).await;
            format!("{error:?}")
        }
    };
    tracing::info!(
        target: AUDIT,
        peer_uid,
        kind,
        outcome,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "ingest request"
    );
}

async fn read_request(read: &mut OwnedReadHalf) -> Result<Request, IngestError> {
    let mut line = Vec::new();
    // Limit before allocation/read, not after an unbounded read_line.
    let mut reader = BufReader::new(read.take(MAX_REQUEST_BYTES as u64 + 1));
    tokio::time::timeout(READ_TIMEOUT, reader.read_until(b'\n', &mut line))
        .await
        .map_err(|_| IngestError::Timeout)?
        .map_err(|_| IngestError::InvalidRequest)?;
    if line.len() > MAX_REQUEST_BYTES || line.last() != Some(&b'\n') {
        return Err(IngestError::InvalidRequest);
    }
    serde_json::from_slice(&line).map_err(|_| IngestError::InvalidRequest)
}

async fn answer(
    request: Request,
    shared: &Shared,
    subscriber: &Semaphore,
    read: OwnedReadHalf,
    out: &mut Out,
) -> Result<(), Failure> {
    let discord = shared.discord.as_ref().ok_or(IngestError::NoCredentials);
    match request {
        Request::Status {} => out.line(Line::Ok(shared.status())).await,
        Request::SetChannels { channels } => {
            let channels = set_channels(shared, channels).await?;
            out.line(Line::Ok(ChannelsReply { channels })).await
        }
        Request::ListGuilds {} => {
            let guilds = bounded(LIST_TIMEOUT, discord?.guilds()).await?;
            out.line(Line::Ok(guilds)).await
        }
        Request::ListChannels { guild_id } => {
            let channels = bounded(LIST_TIMEOUT, discord?.channels(guild_id)).await?;
            out.line(Line::Ok(channels)).await
        }
        Request::History {
            channel_id,
            days,
            limit,
        } => {
            if !(1..=MAX_HISTORY_DAYS).contains(&days)
                || !(1..=MAX_HISTORY_MESSAGES).contains(&limit)
            {
                return Err(IngestError::InvalidRequest.into());
            }
            let history = history(discord?, channel_id, days, limit, out);
            tokio::time::timeout(HISTORY_TIMEOUT, history)
                .await
                .map_err(|_| IngestError::Timeout)?
        }
        Request::Subscribe {
            after_seq,
            instance_id,
        } => {
            let _only = subscriber.try_acquire().map_err(|_| IngestError::Busy)?;
            subscribe(shared, after_seq, instance_id, read, out).await
        }
    }
}

async fn bounded<T>(
    limit: Duration,
    call: impl Future<Output = Result<T, IngestError>>,
) -> Result<T, IngestError> {
    tokio::time::timeout(limit, call)
        .await
        .unwrap_or(Err(IngestError::Timeout))
}

/// Newest first, page by page, so a long scan is never held in memory.
async fn history(
    discord: &Discord,
    channel_id: Snowflake,
    days: u32,
    limit: u32,
    out: &mut Out,
) -> Result<(), Failure> {
    let channel = discord.guild_channel(channel_id).await?;
    let oldest = Snowflake::at_ms(now_ms() - i64::from(days) * 86_400_000);
    let mut before = None;
    let (mut read, mut count, mut undecodable) = (0, 0, 0);
    let complete = loop {
        let asked = PAGE.min(limit.saturating_sub(read));
        if asked == 0 {
            break false;
        }
        let page = discord
            .messages(channel, before.map(|id| ("before", id)), asked)
            .await?;
        read += page.read;
        undecodable += page.undecodable;
        for message in page.messages.into_iter().rev() {
            if message.message_id >= oldest {
                count += 1;
                out.line(Line::<()>::Message(message)).await?;
            }
        }
        before = page.range.map(|(first, _)| first);
        if page.read < asked || before.is_none_or(|first| first < oldest) {
            break true;
        }
    };
    out.line(Line::<()>::End(HistoryEnd {
        count,
        complete,
        undecodable,
    }))
    .await
}

/// Stream until the subscriber closes its side or stops reading.
async fn subscribe(
    shared: &Shared,
    after_seq: u64,
    instance_id: Option<Uuid>,
    mut read: OwnedReadHalf,
    out: &mut Out,
) -> Result<(), Failure> {
    let hub = &shared.hub;
    let next_seq = hub.next_seq();
    let stream = async {
        out.line(Line::Ok(SubscribeReply {
            instance_id: hub.instance_id,
            next_seq,
        }))
        .await?;
        let first_time = instance_id.is_none() && after_seq == 0;
        let mut after = after_seq;
        if !first_time && (instance_id != Some(hub.instance_id) || after_seq >= next_seq) {
            after = 0;
            out.line(stream_gap(0, GapReason::Restarted)).await?;
        }
        let mut latest = hub.latest.subscribe();
        loop {
            let batch = hub.read(after, BATCH);
            if let Some(seq) = batch.lost_until {
                out.line(stream_gap(seq, GapReason::Overflow)).await?;
            }
            for line in &batch.lines {
                out.raw(line.as_bytes()).await?;
            }
            after = batch.last;
            if batch.lines.is_empty() {
                let newer = latest.wait_for(|seq| *seq > after);
                if tokio::time::timeout(PING_INTERVAL, newer).await.is_err() {
                    let state = shared.status().state;
                    out.line(Line::<()>::Ping { state }).await?;
                }
            }
        }
    };
    let mut byte = [0];
    tokio::select! {
        result = stream => result,
        // Nothing may follow the request; end of input means the peer left.
        _ = read.read(&mut byte) => Err(Failure::Gone),
    }
}

fn stream_gap(seq: u64, reason: GapReason) -> Line<()> {
    Line::Gap(Gap {
        seq,
        reason,
        channel_id: None,
    })
}

async fn set_channels(
    shared: &Shared,
    mut channels: Vec<Channel>,
) -> Result<Vec<Channel>, IngestError> {
    normalize(&mut channels).ok_or(IngestError::InvalidRequest)?;
    let _saving = shared.saving.lock().await;
    let (dir, list) = (shared.state_dir.clone(), channels.clone());
    tokio::task::spawn_blocking(move || save_channels(&dir, &list))
        .await
        .map_err(io::Error::other)
        .and_then(|saved| saved)
        .map_err(|error| {
            tracing::error!(%error, "could not save the channel allowlist");
            IngestError::StateUnavailable
        })?;
    shared.set_channels(channels.clone());
    Ok(channels)
}

/// Sort, and refuse too many entries or one channel listed twice.
fn normalize(channels: &mut [Channel]) -> Option<()> {
    channels.sort_by_key(|channel| channel.channel_id);
    let unique = channels
        .windows(2)
        .all(|pair| pair[0].channel_id != pair[1].channel_id);
    (channels.len() <= MAX_CHANNELS && unique).then_some(())
}

/// Temp file, fsync, rename, fsync of the directory. The fixed temp name is
/// safe: writes are serialized and the directory is private to this service.
fn save_channels(dir: &Path, channels: &[Channel]) -> io::Result<()> {
    let temp = dir.join(".channels.json.tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)?;
    file.write_all(&serde_json::to_vec(channels)?)?;
    file.sync_all()?;
    fs::rename(&temp, dir.join(CHANNELS_FILE))?;
    fs::File::open(dir)?.sync_all()
}

/// The stored allowlist, and whether an unusable file was ignored. That
/// starts with no channel at all: nothing is read until Core sets the list.
pub fn load_channels(dir: &Path) -> (Vec<Channel>, bool) {
    let load = || -> io::Result<Vec<Channel>> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(CHANNELS_FILE))?;
        let mut raw = Vec::new();
        file.take(MAX_CHANNELS_BYTES).read_to_end(&mut raw)?;
        let mut channels: Vec<Channel> = serde_json::from_slice(&raw)?;
        normalize(&mut channels).ok_or(io::ErrorKind::InvalidData)?;
        Ok(channels)
    };
    match load() {
        Ok(channels) => (channels, false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (Vec::new(), false),
        Err(error) => {
            tracing::error!(%error, "stored channel allowlist ignored");
            (Vec::new(), true)
        }
    }
}
