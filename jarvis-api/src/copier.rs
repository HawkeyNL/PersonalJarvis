//! Signal copier in Core: which channels are followed, with which
//! owner-approved config, and what became of each signal. Core holds no
//! exchange key and no limit; the copier broker does.
//!
//! Message text is third-party data. It passes through to the owner's preview
//! and is never stored, logged or put in an error.

pub mod broker;
pub mod config;
mod followups;
pub mod gate;
pub mod ingest;
pub mod link;
pub mod preview;
pub mod reader;
pub mod store;
pub mod worker;

use std::ffi::CStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Notify, Semaphore};

use broker::BrokerClient;
use config::Config;
use ingest::{History, IngestClient, IngestError};
use preview::PreviewRow;

/// The ingest's service account (`User=` of `jarvis-signal-ingest.service`).
const INGEST_USER: &CStr = c"jarvis-ingest";
/// The broker's service account (`User=` of `jarvis-copier-broker.service`).
const BROKER_USER: &CStr = c"jarvis-copier";

/// For the parsing of one replay, which cannot be cancelled. With the history
/// before it, it stays below the app's 60 s.
const REPLAY_DEADLINE: Duration = Duration::from_secs(5);

/// How far Discord's clock, which dates the messages, may differ from ours.
/// Wherever a message has to be later than something seen here, it has to be
/// later by more than this.
pub const CLOCK_DIFFERENCE: time::Duration = time::Duration::seconds(5);

/// Core's side of the copier. Absent unless `JARVIS_SIGNAL_INGEST_SOCKET` is
/// set; every copier route then answers 501.
pub struct Copier {
    pub ingest: IngestClient,
    /// One history scan at a time: each may hold several megabytes and uses
    /// the owner's Discord rate limit.
    scans: Arc<Semaphore>,
    pub gate: gate::Gate,
    /// Wakes the reader when a channel may have started or stopped.
    changed: Notify,
    /// Where entries go to be sent. Set by [`worker::start`]; without it they
    /// are only recorded.
    entries: OnceLock<mpsc::Sender<worker::Entry>>,
    /// Whether the reader has read all the ingest had when it connected.
    caught_up: AtomicBool,
    /// Wakes the worker that follows the trades.
    attention: Notify,
    /// Wakes the one that sends follow-ups.
    followups: Notify,
    /// Messages may be missing, and that one has not seen it yet.
    // ponytail: in memory, so a crash right after a gap loses the notice.
    missed: AtomicBool,
    /// The owner asked for a halt and that worker has not seen it yet.
    /// 1: asked, 2: and the broker said that it halted.
    halt_asked: AtomicU8,
}

/// Why a part stays off although its socket is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    SocketPathInvalid,
    AccountMissing,
    AccountUnsafe,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SocketPathInvalid => "the socket path is not absolute",
            Self::AccountMissing => "its service account is missing",
            Self::AccountUnsafe => "its service account must not be root or Core's own user",
        })
    }
}

/// A local service's socket and uid; `None` when no socket is configured.
/// Refuses an account that is root or Core's own user: then any Core-owned
/// socket would pass the uid check.
fn service(socket: &str, user: &CStr) -> Result<Option<(PathBuf, u32)>, Refused> {
    let socket = socket.trim();
    if socket.is_empty() {
        return Ok(None);
    }
    if !Path::new(socket).is_absolute() {
        return Err(Refused::SocketPathInvalid);
    }
    let (uid, _) = crate::peer::lookup_user(user).ok_or(Refused::AccountMissing)?;
    // SAFETY: geteuid has no preconditions.
    if uid == 0 || uid == unsafe { libc::geteuid() } {
        return Err(Refused::AccountUnsafe);
    }
    Ok(Some((socket.into(), uid)))
}

/// The broker client, off without a socket. Works without the ingest: a halt
/// must not depend on Discord.
pub fn configured_broker(socket: &str) -> Result<Option<BrokerClient>, Refused> {
    Ok(service(socket, BROKER_USER)?.map(|(socket, uid)| BrokerClient::new(socket, uid)))
}

impl Copier {
    pub fn new(ingest: IngestClient) -> Self {
        Self {
            ingest,
            scans: Arc::new(Semaphore::new(1)),
            gate: gate::Gate::default(),
            changed: Notify::new(),
            entries: OnceLock::new(),
            caught_up: AtomicBool::new(false),
            attention: Notify::new(),
            followups: Notify::new(),
            missed: AtomicBool::new(false),
            halt_asked: AtomicU8::new(0),
        }
    }

    fn is_caught_up(&self) -> bool {
        self.caught_up.load(Ordering::Acquire)
    }

    fn set_caught_up(&self, caught_up: bool) {
        self.caught_up.store(caught_up, Ordering::Release);
    }

    fn messages_missed(&self) {
        self.missed.store(true, Ordering::Release);
        self.followups.notify_one();
    }

    /// The active channels may have changed. Never waits: the reader brings
    /// the ingest's list up to date.
    pub fn channels_changed(&self) {
        self.changed.notify_one();
        self.attention.notify_one();
    }

    /// The owner asked for a halt, whatever came of it. The worker then checks
    /// that nothing of it is left. `confirmed`: the broker said it halted.
    pub fn halt_asked(&self, confirmed: bool) {
        self.halt_asked
            .fetch_max(1 + u8::from(confirmed), Ordering::AcqRel);
        self.attention.notify_one();
    }

    /// `None` when no socket is configured.
    pub fn configured(socket: &str) -> Result<Option<Self>, Refused> {
        let ingest = service(socket, INGEST_USER)?;
        Ok(ingest.map(|(socket, uid)| Self::new(IngestClient::new(socket, uid))))
    }

    /// The channel's messages of the last `days` days, newest first.
    pub async fn history(&self, channel_id: &str, days: u32) -> Result<History, IngestError> {
        let _scan = self.scans.try_acquire().map_err(|_| IngestError::Busy)?;
        self.ingest.history(channel_id, days).await
    }

    /// What `config` would have made of those messages, and whether they are
    /// complete. Nothing is stored.
    pub async fn preview(
        &self,
        channel_id: &str,
        days: u32,
        config: Config,
    ) -> Result<(Vec<PreviewRow>, bool), IngestError> {
        let scan = self
            .scans
            .clone()
            .try_acquire_owned()
            .map_err(|_| IngestError::Busy)?;
        let history = self.ingest.history(channel_id, days).await?;
        tokio::task::spawn_blocking(move || {
            // Held until the work ends, also when the caller has gone.
            let _scan = scan;
            let deadline = Instant::now() + REPLAY_DEADLINE;
            let (rows, finished) = preview::replay(config.template(), history.messages, deadline);
            (rows, history.complete && finished)
        })
        .await
        .map_err(|_| IngestError::Unavailable)
    }
}
