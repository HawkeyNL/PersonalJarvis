//! The broker side of the socket: peer-uid gate, bounded framing, the fixed
//! request dispatch and one audit line per connection.

use std::{
    fs,
    future::Future,
    io::Write as _,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use serde::Serialize;
use time::OffsetDateTime;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{OwnedSemaphorePermit, Semaphore},
};

use jarvis_copier_risk::Environment;
use jarvis_weex::Client;

use crate::{
    creds::Clients,
    exec::{clock_ms, lock, pass_without_client, release, try_lock, Desk, Trader},
    ledger::{signal_key, CopiedTrade, LedgerStore},
    signed::PinnedKeys,
    state::{record_sha256, EnvStore, Store},
    AutoDisable, BrokerError, BrokerRequest, EnvironmentStatus, HaltReply, HaltState, Issue,
    MandateReply, MessageId, ReleaseReply, ReleaseRequest, Reply, StatusReply, TradeReply,
    MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
};

/// Audit log target: one line per connection, never a key, signature or
/// request content.
const AUDIT: &str = "jarvis_copier_broker::audit";
/// Connections whose request is being read, at most [`READ_TIMEOUT`] each.
/// Root has its own, so connections from Core never keep root out.
const CORE_INTAKE: usize = 16;
const ROOT_INTAKE: usize = 4;
/// Requests being carried out. One that is stuck keeps its slot.
const CORE_REQUESTS: usize = 8;
const ROOT_REQUESTS: usize = 1;
/// For a Halt that finds no slot among those.
const HALT_REQUESTS: usize = 1;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Order requests in flight or waiting for each other. Half of Core's
/// requests, so slow orders leave room for the others.
const MAX_ORDERS: usize = 4;
/// One state change: a verify and one fsynced write.
const EXECUTE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a caller waits for an order request. The orders are not
/// interrupted by this: the sequence runs on and its trade shows in Status.
const ORDER_TIMEOUT: Duration = Duration::from_secs(45);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
const ROOT_UID: u32 = 0;

/// Everything the broker serves from.
pub struct Broker {
    pub store: Mutex<Store>,
    pub keys: Option<PinnedKeys>,
    pub clients: Clients,
    pub live_enabled: bool,
    /// Core's service uid: may send every request.
    pub core_uid: u32,
    pub simulation: Desk,
    pub production: Desk,
    pub requests: Requests,
}

/// Requests that can still change a trade.
#[derive(Default)]
pub struct Requests {
    /// Accepted connections whose request is not read yet.
    reading: AtomicUsize,
    /// Signals that an Open or a follow-up is waiting or running for. A
    /// signal is listed once for each request.
    running: Mutex<Vec<(Environment, String)>>,
}

/// Counts in [`Requests::reading`] for as long as it lives.
struct Reading(Arc<Broker>);

impl Reading {
    fn new(broker: &Arc<Broker>) -> Self {
        broker.requests.reading.fetch_add(1, Ordering::SeqCst);
        Self(broker.clone())
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        self.0.requests.reading.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Is listed in [`Requests::running`] for as long as it lives.
struct Running {
    broker: Arc<Broker>,
    signal: (Environment, String),
}

impl Running {
    fn new(broker: &Arc<Broker>, request: &BrokerRequest) -> Option<Self> {
        let signal = match request {
            BrokerRequest::Open { request } => (
                request.environment,
                signal_key(&request.strategy_id, &request.message_id),
            ),
            BrokerRequest::Followup { request } => (
                request.environment,
                signal_key(&request.strategy_id, &request.target_message_id),
            ),
            // Not a Release: it must see whether one of these runs.
            _ => return None,
        };
        lock(&broker.requests.running).push(signal.clone());
        Some(Self {
            broker: broker.clone(),
            signal,
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut running = lock(&self.broker.requests.running);
        if let Some(i) = running.iter().position(|signal| *signal == self.signal) {
            running.swap_remove(i);
        }
    }
}

impl Broker {
    fn desk(&self, environment: Environment) -> (&Desk, Option<&Client>) {
        match environment {
            Environment::Simulation => (&self.simulation, self.clients.simulation.as_ref()),
            Environment::Production => (&self.production, self.clients.production.as_ref()),
        }
    }

    fn is_running(&self, signal: &(Environment, String)) -> bool {
        self.requests.reading.load(Ordering::SeqCst) > 0
            || lock(&self.requests.running).contains(signal)
    }

    fn release(&self, request: &ReleaseRequest) -> Result<ReleaseReply, BrokerError> {
        let environment = request.environment;
        let (desk, client) = self.desk(environment);
        let present = self.clients.present;
        let key = signal_key(&request.strategy_id, &request.message_id);
        let asked = release::Asked {
            store: &self.store,
            desk,
            client,
            has_key_files: match environment {
                Environment::Simulation => present.simulation,
                Environment::Production => present.production,
            },
            running: self.is_running(&(environment, key)),
        };
        tokio::runtime::Handle::current().block_on(asked.release(request))
    }

    /// What became of a signal. The order matters: a request is counted as
    /// being read until it is listed as running, and is listed until the
    /// ledger has what it did.
    fn trade(
        &self,
        environment: Environment,
        key: String,
        followup_id: Option<&MessageId>,
    ) -> Result<TradeReply, BrokerError> {
        if self.desk(environment).0.ledger_too_new {
            return Err(BrokerError::LedgerTooNew);
        }
        let signal = (environment, key);
        let running = self.is_running(&signal);
        let ledger = self.desk(environment).0.ledger();
        let trade = ledger.ledger().find(&signal.1);
        Ok(TradeReply {
            trade: trade.map(CopiedTrade::status),
            running,
            ledger_since_ms: ledger.ledger().complete_since_ms(),
            followup_handled: trade
                .zip(followup_id)
                .is_some_and(|(trade, id)| trade.followups.contains(id)),
        })
    }

    fn asked(&self, environment: Option<Environment>) -> impl Iterator<Item = &Desk> {
        [&self.simulation, &self.production]
            .into_iter()
            .filter(move |desk| environment.is_none_or(|asked| asked == desk.environment))
    }

    /// Without a lock or the disk: an order sequence in flight stops at its
    /// next order, and the watchdogs cancel entries, save the halt and carry
    /// out a flatten, whatever becomes of the request itself.
    fn raise_halt(&self, environment: Option<Environment>, flatten: bool) {
        for desk in self.asked(environment) {
            desk.halted.raise(flatten);
            desk.wake();
        }
    }

    fn halts(&self, mut reply: HaltReply) -> HaltReply {
        reply.simulation.ledger_too_new = self.simulation.ledger_too_new;
        reply.production.ledger_too_new = self.production.ledger_too_new;
        reply
    }

    /// The answer to a halt that was raised but not carried out as a request
    /// (yet). Never waits. While the state is in use, `persisted` is false
    /// for both environments and a flatten from an earlier halt is not shown.
    fn raised_halt(&self, environment: Option<Environment>, flatten: bool) -> HaltReply {
        tracing::warn!("copier halt raised, but not carried out as a request in time");
        if let Some(store) = try_lock(&self.store) {
            return self.halts(store.halt_reply());
        }
        let state = |desk: &Desk| {
            let asked = environment.is_none_or(|asked| asked == desk.environment);
            let raised = desk.halted.state();
            HaltState {
                flatten_pending: raised.flatten_pending || (asked && flatten),
                persisted: false,
                ..raised
            }
        };
        self.halts(HaltReply {
            simulation: state(&self.simulation),
            production: state(&self.production),
        })
    }

    fn trader(&self, environment: Environment) -> Result<Trader<'_>, BrokerError> {
        let (desk, client) = self.desk(environment);
        if desk.ledger_too_new {
            return Err(BrokerError::LedgerTooNew);
        }
        // Without the live gate there is no production client, so a stored
        // production mandate can never reach an order.
        let client = client.ok_or(match environment {
            Environment::Simulation => BrokerError::CredentialsMissing,
            Environment::Production if self.live_enabled => BrokerError::CredentialsMissing,
            Environment::Production => BrokerError::EnvironmentNotEnabled,
        })?;
        Ok(Trader {
            store: &self.store,
            desk,
            client,
        })
    }

    /// See [`Trader::cancel_unwanted_entries`]; on a blocking thread because
    /// it waits for locks that are held during file writes. Then saves a
    /// raised halt: a pass may be busy for long.
    pub(crate) async fn cancel_unwanted(
        self: &Arc<Self>,
        environment: Environment,
    ) -> Option<Duration> {
        let broker = self.clone();
        let done = tokio::task::spawn_blocking(move || {
            let limited = broker.trader(environment).ok().and_then(|trader| {
                tokio::runtime::Handle::current().block_on(trader.cancel_unwanted_entries())
            });
            // Not while it is in use: the next round must not wait for that.
            if let Some(mut store) = try_lock(&broker.store) {
                store.settle(OffsetDateTime::now_utc());
            }
            limited
        });
        done.await.unwrap_or_else(|error| {
            tracing::error!(%error, "cancelling unwanted entries failed");
            None
        })
    }

    /// One watchdog pass; runs on a blocking thread like every sequence.
    pub(crate) async fn pass(self: &Arc<Self>, environment: Environment) -> bool {
        let broker = self.clone();
        tokio::task::spawn_blocking(move || match broker.trader(environment) {
            Ok(trader) => tokio::runtime::Handle::current().block_on(trader.pass()),
            Err(_) => pass_without_client(&broker.store, broker.desk(environment).0),
        })
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "copier watchdog pass failed");
            false
        })
    }

    pub(crate) fn status(&self) -> StatusReply {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let envs = [&store.simulation, &store.production];
        let mut issues = Vec::new();
        if self.clients.simulation.is_none()
            || (self.live_enabled && self.clients.production.is_none())
        {
            issues.push(Issue::CredentialsMissing);
        }
        let refused = self.clients.any(Client::is_key_refused);
        if refused.simulation || refused.production {
            issues.push(Issue::CredentialsRefused);
        }
        if self.keys.as_ref().is_none_or(PinnedKeys::is_empty) {
            issues.push(Issue::TrustedKeysMissing);
        }
        if envs.iter().any(|env| env.was_reset()) {
            issues.push(Issue::StateReset);
        }
        if envs.iter().any(|env| !env.halt_state().persisted) {
            issues.push(Issue::HaltNotPersisted);
        }
        if self.clients.production.is_none()
            && store.production.strategies().iter().any(|s| s.enabled)
        {
            issues.push(Issue::ProductionMandatesWhileLiveDisabled);
        }
        let desks = [&self.simulation, &self.production];
        let ledgers = desks.map(Desk::ledger);
        if ledgers.iter().any(|ledger| ledger.was_reset()) {
            issues.push(Issue::LedgerReset);
        }
        if desks.iter().any(|desk| desk.ledger_too_new) {
            issues.push(Issue::LedgerTooNew);
        }
        if ledgers.iter().any(|ledger| ledger.had_newer_fields()) {
            issues.push(Issue::LedgerNewerFields);
        }
        if ledgers.iter().any(|ledger| !ledger.is_persisted()) {
            issues.push(Issue::LedgerNotPersisted);
        }
        let strategies = |env: &EnvStore, ledger: &LedgerStore| {
            let mut strategies = env.strategies();
            for strategy in strategies.iter_mut().filter(|s| !s.enabled) {
                strategy.disabled_reason = ledger.ledger().disabled.get(&strategy.id).copied();
            }
            strategies
        };
        let [simulation, production] = [0, 1].map(|i| strategies(envs[i], &ledgers[i]));
        let by_signer =
            |s: &crate::StrategyStatus| s.disabled_reason == Some(AutoDisable::SignerNotTrusted);
        if envs.iter().any(|env| env.is_halted_for_signer())
            || simulation.iter().chain(&production).any(by_signer)
        {
            issues.push(Issue::SignerNotTrusted);
        }
        if [&simulation, &production]
            .iter()
            .any(|list| list.iter().any(|s| s.disabled_reason.is_some()))
        {
            issues.push(Issue::StrategyAutoDisabled);
        }
        let available = self.clients.available();
        // Nobody watches an open trade without a client or with a key that WEEX
        // refuses for it.
        let watched = self.clients.any(|client| !client.is_watch_refused());
        // A trade that waits for no order is watched without them.
        let orders = self.clients.any(|client| !client.is_order_read_refused());
        let attention = |ledger: &LedgerStore, watched: bool, orders: bool| {
            let mut trades = ledger.ledger().trades.iter();
            trades.any(|trade| {
                let unwatched = !watched || !orders && trade.needs_orders();
                trade.has_appeared() || trade.is_open() && (trade.issue.is_some() || unwatched)
            })
        };
        if attention(&ledgers[0], watched.simulation, orders.simulation)
            || attention(&ledgers[1], watched.production, orders.production)
        {
            issues.push(Issue::TradeNeedsAttention);
        }
        let present = self.clients.present;
        let env_status = |i: usize, available, credentials, strategies| {
            let env = envs[i];
            let halt = env.halt_state();
            EnvironmentStatus {
                available: available && !desks[i].ledger_too_new,
                credentials,
                halted: halt.halted,
                flatten_pending: halt.flatten_pending,
                halt_persisted: halt.persisted,
                reset: env.was_reset(),
                ledger_too_new: desks[i].ledger_too_new,
                halt_sha256: hex::encode(env.state().halt_sha256()),
                reconciled: desks[i].is_reconciled(),
                account: ledgers[i].ledger().account(desks[i].balance(), clock_ms()),
                strategies,
                trades: ledgers[i].ledger().status(),
            }
        };
        StatusReply {
            version: env!("CARGO_PKG_VERSION").into(),
            live_enabled: self.live_enabled,
            issues,
            simulation: env_status(0, available.simulation, present.simulation, simulation),
            production: env_status(1, available.production, present.production, production),
        }
    }
}

/// Root (the `jarvis` CLI) may read the status and halt or resume the
/// copier, even while Core is down; only Core may change mandates. Only root
/// may end a trade by hand.
pub fn authorize(peer_uid: u32, core_uid: u32, request: &BrokerRequest) -> Result<(), BrokerError> {
    let root_allowed = matches!(
        request,
        BrokerRequest::Status {} | BrokerRequest::Halt { .. } | BrokerRequest::Resume { .. }
    );
    let root_only = matches!(request, BrokerRequest::Release { .. });
    if (peer_uid == core_uid && !root_only) || (peer_uid == ROOT_UID && (root_allowed || root_only))
    {
        Ok(())
    } else {
        Err(BrokerError::PeerNotAllowed)
    }
}

/// Bind the socket (0660; the parent directory comes from systemd), replacing
/// only a stale socket of this uid, never another file type or owner.
pub fn bind(socket: &Path) -> std::io::Result<UnixListener> {
    if let Ok(meta) = fs::symlink_metadata(socket) {
        if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
            return Err(std::io::Error::other(
                "refusing unsafe existing broker path",
            ));
        }
        fs::remove_file(socket)?;
    }
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o660))?;
    Ok(listener)
}

/// Serve and run the watchdogs until `shutdown` resolves, then wait up to
/// [`DRAIN_TIMEOUT`] for requests and passes in flight. Whatever does not
/// finish in time is abandoned: the ledger already names every order, and
/// the next start reconciles before it accepts an Open. An accept error ends
/// the loop (systemd restarts).
pub async fn serve(
    listener: UnixListener,
    broker: Arc<Broker>,
    shutdown: impl Future<Output = ()>,
) -> std::io::Result<()> {
    // The kernel-reported peer uid is the only authority; nothing in the
    // request can claim an identity.
    let peer_uid = |stream: &UnixStream| stream.peer_cred().ok().map(|cred| cred.uid());
    serve_peers(listener, broker, shutdown, peer_uid).await
}

/// `peer_uid` is a parameter for the tests only, which cannot connect as root.
pub(crate) async fn serve_peers(
    listener: UnixListener,
    broker: Arc<Broker>,
    shutdown: impl Future<Output = ()>,
    peer_uid: impl Fn(&UnixStream) -> Option<u32>,
) -> std::io::Result<()> {
    let slots = Slots::new();
    let mut watchdogs = tokio::task::JoinSet::new();
    for environment in [Environment::Simulation, Environment::Production] {
        let (watching, cancelling) = (broker.clone(), broker.clone());
        watchdogs.spawn(async move {
            let desk = watching.desk(environment).0;
            desk.watch(|| watching.pass(environment)).await;
        });
        watchdogs.spawn(async move {
            let desk = cancelling.desk(environment).0;
            desk.watch_entries(|| cancelling.cancel_unwanted(environment))
                .await;
        });
    }
    // Only reads, so it is dropped with this function instead of drained.
    let mut readers = tokio::task::JoinSet::new();
    for environment in [Environment::Simulation, Environment::Production] {
        let broker = broker.clone();
        readers.spawn(async move {
            if let Ok(trader) = broker.trader(environment) {
                trader.watch_balance().await;
            }
        });
    }
    tokio::pin!(shutdown);
    let result = loop {
        let stream = tokio::select! {
            () = &mut shutdown => break Ok(()),
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => break Err(error),
            },
        };
        let peer_uid = peer_uid(&stream);
        let Some(peer_uid) = peer_uid.filter(|uid| *uid == broker.core_uid || *uid == ROOT_UID)
        else {
            tracing::warn!(target: AUDIT, peer_uid, outcome = "peer_refused", "copier broker request");
            continue;
        };
        let Some(intake) = slots.intake.try_acquire(peer_uid) else {
            // Best effort and non-blocking (the std socket keeps O_NONBLOCK).
            if let Ok(mut stream) = stream.into_std() {
                let _ = stream.write(&error_line(BrokerError::Busy));
            }
            tracing::warn!(target: AUDIT, peer_uid, outcome = "busy", "copier broker request");
            continue;
        };
        let (broker, slots) = (broker.clone(), slots.clone());
        // Here and not in the task: connections are accepted in order, so a
        // later request sees every earlier one.
        let reading = Reading::new(&broker);
        tokio::spawn(handle(stream, broker, peer_uid, slots, intake, reading));
    };
    // New clients are refused at once instead of waiting in the backlog.
    drop(listener);
    broker.simulation.stop();
    broker.production.stop();
    let drained = async {
        slots.intake.drain().await;
        // No halt is raised after this.
        let settling = broker.clone();
        let settled = tokio::task::spawn_blocking(move || {
            lock(&settling.store).settle(OffsetDateTime::now_utc());
        });
        slots.requests.drain().await;
        let _ = slots.halts.acquire_many(HALT_REQUESTS as u32).await;
        let _ = settled.await;
        while watchdogs.join_next().await.is_some() {}
    };
    if tokio::time::timeout(DRAIN_TIMEOUT, drained).await.is_err() {
        tracing::warn!(target: AUDIT, "copier broker stopped with requests in flight");
    }
    result
}

/// A connection holds an intake slot until its request is read and has, or
/// was refused, a slot to be carried out.
#[derive(Clone)]
struct Slots {
    intake: Pool,
    requests: Pool,
    halts: Arc<Semaphore>,
    exchange: ExchangeSlots,
}

/// One part for Core and one reserved for root.
#[derive(Clone)]
struct Pool {
    core: Arc<Semaphore>,
    root: Arc<Semaphore>,
    size: (u32, u32),
}

/// Requests that wait for WEEX. Reading the contract list has one slot of
/// its own, so it never makes an order request busy.
#[derive(Clone)]
struct ExchangeSlots {
    orders: Arc<Semaphore>,
    symbols: Arc<Semaphore>,
}

impl Slots {
    fn new() -> Self {
        Self {
            intake: Pool::new(CORE_INTAKE, ROOT_INTAKE),
            requests: Pool::new(CORE_REQUESTS, ROOT_REQUESTS),
            halts: Arc::new(Semaphore::new(HALT_REQUESTS)),
            exchange: ExchangeSlots {
                orders: Arc::new(Semaphore::new(MAX_ORDERS)),
                symbols: Arc::new(Semaphore::new(1)),
            },
        }
    }
}

impl Pool {
    fn new(core: usize, root: usize) -> Self {
        Self {
            core: Arc::new(Semaphore::new(core)),
            root: Arc::new(Semaphore::new(root)),
            size: (core as u32, root as u32),
        }
    }

    fn try_acquire(&self, peer_uid: u32) -> Option<OwnedSemaphorePermit> {
        let pool = if peer_uid == ROOT_UID {
            &self.root
        } else {
            &self.core
        };
        pool.clone().try_acquire_owned().ok()
    }

    /// Resolves once every slot is free.
    async fn drain(&self) {
        let core = self.core.acquire_many(self.size.0);
        let root = self.root.acquire_many(self.size.1);
        let _ = tokio::join!(core, root);
    }
}

async fn handle(
    stream: UnixStream,
    broker: Arc<Broker>,
    peer_uid: u32,
    slots: Slots,
    intake: OwnedSemaphorePermit,
    reading: Reading,
) {
    let started = Instant::now();
    let (read, mut write) = stream.into_split();
    let request = read_request(read).await;
    let running = request.as_ref().ok().and_then(|r| Running::new(&broker, r));
    drop(reading);
    let (kind, strategy, device) = match &request {
        Ok(request) => (
            request.kind(),
            request.strategy_id().map(|id| crate::mask(id.as_str())),
            request
                .device_id()
                .map(|id| crate::mask(&id.simple().to_string())),
        ),
        Err(_) => ("invalid", None, None),
    };
    let reply = match request {
        Ok(request) => match authorize(peer_uid, broker.core_uid, &request) {
            Ok(()) => run(broker, request, peer_uid, slots, intake, running).await,
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    let outcome = match &reply {
        Ok(_) => "ok".to_string(),
        Err(error) => format!("{error:?}"),
    };
    let line = reply.unwrap_or_else(error_line);
    let written = tokio::time::timeout(WRITE_TIMEOUT, write.write_all(&line)).await;
    tracing::info!(
        target: AUDIT,
        peer_uid,
        kind,
        strategy = strategy.as_deref(),
        device = device.as_deref(),
        outcome,
        reply_sent = matches!(written, Ok(Ok(()))),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "copier broker request"
    );
}

/// Carry out an authorised request. State changes and order sequences do
/// blocking file I/O. The permits move into the blocking task, so a state
/// change stuck on the disk or a slow order sequence keeps its slot after the
/// reply timed out. A halt works before and without any of that.
async fn run(
    broker: Arc<Broker>,
    request: BrokerRequest,
    peer_uid: u32,
    slots: Slots,
    intake: OwnedSemaphorePermit,
    running: Option<Running>,
) -> Result<Vec<u8>, BrokerError> {
    let halt = match &request {
        BrokerRequest::Halt {
            flatten,
            environment,
        } => Some((*environment, *flatten)),
        _ => None,
    };
    if let Some((environment, flatten)) = halt {
        broker.raise_halt(environment, flatten);
    }
    let permit = slots.requests.try_acquire(peer_uid).or_else(|| {
        let reserve = halt.map(|_| slots.halts.clone());
        reserve?.try_acquire_owned().ok()
    });
    drop(intake);
    let unfinished = |broker: &Broker, error| match halt {
        Some((environment, flatten)) => encode(broker.raised_halt(environment, flatten)),
        None => Err(error),
    };
    let Some(permit) = permit else {
        return unfinished(&broker, BrokerError::Busy);
    };
    let exchange = slots.exchange;
    let (timeout, slot) = match request {
        BrokerRequest::Open { .. } | BrokerRequest::Followup { .. } => {
            (ORDER_TIMEOUT, Some(exchange.orders))
        }
        // It waits for a pass or an order, and reads WEEX.
        BrokerRequest::Release { .. } => (ORDER_TIMEOUT, None),
        BrokerRequest::Symbols { .. } => (EXECUTE_TIMEOUT, Some(exchange.symbols)),
        _ => (EXECUTE_TIMEOUT, None),
    };
    let slot = slot.map(Semaphore::try_acquire_owned).transpose();
    let slot = slot.map_err(|_| BrokerError::Busy)?;
    let executing = broker.clone();
    let task = tokio::task::spawn_blocking(move || {
        let _until_done = (permit, slot, running);
        execute(&executing, request, OffsetDateTime::now_utc())
    });
    match tokio::time::timeout(timeout, task).await {
        Ok(done) => done.unwrap_or(Err(BrokerError::StateUnavailable)),
        Err(_) => unfinished(&broker, BrokerError::Timeout),
    }
}

async fn read_request(read: impl AsyncRead + Unpin) -> Result<BrokerRequest, BrokerError> {
    let mut line = Vec::new();
    // Limit before allocation/read, not after an unbounded read_line.
    let mut reader = BufReader::new(read.take(MAX_REQUEST_BYTES as u64 + 1));
    tokio::time::timeout(READ_TIMEOUT, reader.read_until(b'\n', &mut line))
        .await
        .map_err(|_| BrokerError::Timeout)?
        .map_err(|_| BrokerError::InvalidRequest)?;
    if line.len() > MAX_REQUEST_BYTES || line.last() != Some(&b'\n') {
        return Err(BrokerError::InvalidRequest);
    }
    serde_json::from_slice(&line).map_err(|_| BrokerError::InvalidRequest)
}

/// The fixed dispatch. Runs on a blocking thread of the runtime: state
/// changes fsync, and Open waits there for the exchange.
pub fn execute(
    broker: &Broker,
    request: BrokerRequest,
    now: OffsetDateTime,
) -> Result<Vec<u8>, BrokerError> {
    let store = || broker.store.lock().unwrap_or_else(|e| e.into_inner());
    let keys = broker.keys.as_ref();
    match request {
        BrokerRequest::Status {} => encode(broker.status()),
        BrokerRequest::Halt {
            flatten,
            environment,
        } => {
            let reply = store().halt(environment, flatten, now);
            broker.asked(environment).for_each(Desk::wake);
            encode(broker.halts(reply))
        }
        BrokerRequest::Resume { signed } => {
            if broker.desk(signed.operation.environment).0.ledger_too_new {
                return Err(BrokerError::LedgerTooNew);
            }
            if signed.operation.environment == Environment::Production {
                broker.trader(Environment::Production)?;
            }
            let mut store = store();
            store
                .env_mut(signed.operation.environment)
                .resume(&signed, keys, now)?;
            encode(broker.halts(store.halt_reply()))
        }
        BrokerRequest::SetMandate { signed } => {
            // The live gate: a production mandate needs the production
            // client, which exists only when live is enabled on the host.
            let production = broker.clients.production.is_some();
            let environment = signed.operation.mandate.environment;
            let status = store()
                .env_mut(environment)
                .set_mandate(&signed, keys, production, now)?;
            // The owner has seen why it was disabled and signed again.
            let mut ledger = broker.desk(environment).0.ledger();
            if ledger.ledger().disabled.contains_key(&status.id) {
                let _ = ledger.update(|ledger| ledger.disabled.remove(&status.id));
            }
            encode(status)
        }
        BrokerRequest::Tighten {
            strategy_id,
            mandate,
        } => {
            let status =
                store()
                    .env_mut(mandate.environment)
                    .tighten(&strategy_id, &mandate, now)?;
            broker.desk(mandate.environment).0.wake();
            encode(status)
        }
        BrokerRequest::Disable {
            strategy_id,
            environment,
        } => {
            let status = store().env_mut(environment).disable(&strategy_id, now)?;
            broker.desk(environment).0.wake();
            encode(status)
        }
        BrokerRequest::Open { request } => {
            let trader = broker.trader(request.environment)?;
            encode(tokio::runtime::Handle::current().block_on(trader.open(&request))?)
        }
        BrokerRequest::Followup { request } => {
            let trader = broker.trader(request.environment)?;
            encode(tokio::runtime::Handle::current().block_on(trader.followup(&request))?)
        }
        BrokerRequest::Mandate {
            strategy_id,
            environment,
        } => {
            let mut store = store();
            let strategies = &store.env_mut(environment).state().strategies;
            let record = strategies.get(&strategy_id);
            encode(MandateReply {
                mandate: record.map(|record| record.mandate.clone()),
                mandate_sha256: hex::encode(record_sha256(record)),
            })
        }
        BrokerRequest::Trade {
            strategy_id,
            environment,
            message_id,
            followup_id,
        } => {
            let key = signal_key(&strategy_id, &message_id);
            encode(broker.trade(environment, key, followup_id.as_ref())?)
        }
        BrokerRequest::Release { request } => encode(broker.release(&request)?),
        BrokerRequest::Symbols { environment } => {
            let trader = broker.trader(environment)?;
            encode(tokio::runtime::Handle::current().block_on(trader.symbols())?)
        }
    }
}

fn encode<T: Serialize>(data: T) -> Result<Vec<u8>, BrokerError> {
    let mut line =
        serde_json::to_vec(&Reply::Ok(data)).map_err(|_| BrokerError::StateUnavailable)?;
    line.push(b'\n');
    if line.len() > MAX_REPLY_BYTES {
        return Err(BrokerError::StateUnavailable);
    }
    Ok(line)
}

pub(crate) fn error_line(error: BrokerError) -> Vec<u8> {
    let mut line = serde_json::to_vec(&Reply::<()>::Error(error))
        .unwrap_or_else(|_| br#"{"error":{"code":"state_unavailable"}}"#.to_vec());
    line.push(b'\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        creds::{self, tests::FAKE_PARTS},
        signed::tests::{device, mandate_grant, sign, NO_STATE},
        signed::ResumeGrant,
        StrategyId,
    };

    const CORE: u32 = 1234;

    /// Approvals carry whole seconds.
    fn now() -> OffsetDateTime {
        OffsetDateTime::now_utc().replace_nanosecond(0).unwrap()
    }

    fn broker(state: &Path, creds: Option<&Path>, live: bool, core_uid: u32) -> Broker {
        fs::set_permissions(state, fs::Permissions::from_mode(0o700)).unwrap();
        // Opened before the test signs: fresh stores refuse approvals issued
        // within the clock skew of their start.
        let opened = now() - time::Duration::minutes(1);
        let uid = unsafe { libc::geteuid() };
        let mut store = Store::open(state, uid, opened).unwrap();
        let mut desk = |env| Desk::open(state, uid, env, &mut store, opened).unwrap();
        Broker {
            simulation: desk(Environment::Simulation),
            production: desk(Environment::Production),
            store: Mutex::new(store),
            keys: Some(device().2),
            clients: creds::build_clients(creds, live),
            live_enabled: live,
            core_uid,
            requests: Requests::default(),
        }
    }

    fn reply(line: &[u8]) -> serde_json::Value {
        assert_eq!(line.last(), Some(&b'\n'));
        serde_json::from_slice(line).unwrap()
    }

    fn run(broker: &Broker, request: BrokerRequest) -> serde_json::Value {
        match execute(broker, request, now()) {
            Ok(line) => reply(&line),
            Err(error) => reply(&error_line(error)),
        }
    }

    fn open_request(strategy: &str, environment: &str) -> BrokerRequest {
        serde_json::from_value(serde_json::json!({"kind": "open", "request": {
            "strategy_id": strategy, "environment": environment, "message_id": "1",
            "posted_at_ms": 1, "intent": {"instrument": "BTCUSDT", "side": "buy",
            "entry": "market", "sl": "1", "tps": []}
        }}))
        .unwrap()
    }

    #[test]
    fn root_keeps_a_slot_when_core_holds_all_of_them() {
        let slots = Slots::new().requests;
        let core: Vec<_> = (0..CORE_REQUESTS)
            .map(|_| slots.try_acquire(CORE).unwrap())
            .collect();
        assert!(slots.try_acquire(CORE).is_none());
        let root = slots.try_acquire(ROOT_UID);
        assert!(root.is_some());
        assert!(slots.try_acquire(ROOT_UID).is_none());
        drop(core);
        assert!(slots.try_acquire(CORE).is_some());
    }

    #[test]
    fn production_mandates_while_live_is_off_are_flagged() {
        let state = tempfile::tempdir().unwrap();
        let creds_dir = tempfile::tempdir().unwrap();
        creds::tests::write_weex(creds_dir.path(), creds::SIMULATION_CREDENTIAL);
        creds::tests::write_weex(creds_dir.path(), creds::PRODUCTION_CREDENTIAL);
        let live = broker(state.path(), Some(creds_dir.path()), true, CORE);
        let (key, device_id, _) = device();
        let expires = crate::state::now_ms(now()) + 86_400_000;
        let grant = mandate_grant("alpha", Environment::Production, expires, NO_STATE);
        let signed = sign(&key, device_id, grant, now());
        assert_eq!(
            run(&live, BrokerRequest::SetMandate { signed })["ok"]["enabled"],
            true
        );
        let flag = serde_json::json!("production_mandates_while_live_disabled");
        let issues =
            |broker: &Broker| run(broker, BrokerRequest::Status {})["ok"]["issues"].clone();
        assert!(!issues(&live).as_array().unwrap().contains(&flag));
        drop(live);
        // Live switched off on the host: the stored mandate is flagged.
        let off = broker(state.path(), Some(creds_dir.path()), false, CORE);
        assert!(issues(&off).as_array().unwrap().contains(&flag));
    }

    #[test]
    fn without_a_usable_key_nothing_is_sent_and_status_says_why() {
        let followup = |environment: &str| -> BrokerRequest {
            serde_json::from_value(serde_json::json!({"kind": "followup", "request": {
                "strategy_id": "alpha", "environment": environment, "message_id": "2",
                "posted_at_ms": 1, "link": "reply", "target_message_id": "1",
                "actions": ["close_all"]}}))
            .unwrap()
        };
        let missing: fn(&Path) = |secret| fs::remove_file(secret).unwrap();
        let unreadable: fn(&Path) =
            |secret| fs::set_permissions(secret, fs::Permissions::from_mode(0o644)).unwrap();
        for spoil in [missing, unreadable] {
            for (environment, name, other) in [
                ("simulation", creds::SIMULATION_CREDENTIAL, "production"),
                ("production", creds::PRODUCTION_CREDENTIAL, "simulation"),
            ] {
                let state = tempfile::tempdir().unwrap();
                let keys = tempfile::tempdir().unwrap();
                creds::tests::write_weex(keys.path(), creds::SIMULATION_CREDENTIAL);
                creds::tests::write_weex(keys.path(), creds::PRODUCTION_CREDENTIAL);
                spoil(&keys.path().join(format!("{name}_secret")));
                let broker = broker(state.path(), Some(keys.path()), true, CORE);
                for request in [open_request("alpha", environment), followup(environment)] {
                    assert_eq!(
                        run(&broker, request),
                        serde_json::json!({"error": {"code": "credentials_missing"}})
                    );
                }
                let status = run(&broker, BrokerRequest::Status {});
                let issues = status["ok"]["issues"].as_array().unwrap();
                assert!(issues.contains(&"credentials_missing".into()), "{issues:?}");
                assert_eq!(status["ok"][environment]["available"], false);
                assert_eq!(status["ok"][other]["available"], true);
            }
        }
    }

    #[test]
    fn peer_allowlist() {
        let status = BrokerRequest::Status {};
        let halt = BrokerRequest::Halt {
            flatten: false,
            environment: None,
        };
        let disable: BrokerRequest = serde_json::from_str(
            r#"{"kind":"disable","strategy_id":"a","environment":"production"}"#,
        )
        .unwrap();
        let tighten = BrokerRequest::Tighten {
            strategy_id: "a".to_string().try_into().unwrap(),
            mandate: mandate_grant("a", Environment::Simulation, 1, NO_STATE).mandate,
        };
        let (key, device_id, _) = device();
        let resume = BrokerRequest::Resume {
            signed: sign(
                &key,
                device_id,
                ResumeGrant {
                    environment: Environment::Production,
                    expected_state_sha256: NO_STATE.into(),
                },
                now(),
            ),
        };
        let set = BrokerRequest::SetMandate {
            signed: sign(
                &key,
                device_id,
                mandate_grant("a", Environment::Simulation, 1, NO_STATE),
                now(),
            ),
        };
        let open = open_request("a", "simulation");
        let mandate = BrokerRequest::Mandate {
            strategy_id: "a".to_string().try_into().unwrap(),
            environment: Environment::Simulation,
        };
        let trade = BrokerRequest::Trade {
            strategy_id: "a".to_string().try_into().unwrap(),
            environment: Environment::Simulation,
            message_id: "1".to_string().try_into().unwrap(),
            followup_id: None,
        };
        let symbols = BrokerRequest::Symbols {
            environment: Environment::Simulation,
        };
        for request in [
            &status, &halt, &resume, &disable, &tighten, &set, &open, &mandate, &symbols, &trade,
        ] {
            assert_eq!(authorize(CORE, CORE, request), Ok(()), "{}", request.kind());
            assert_eq!(
                authorize(CORE + 1, CORE, request),
                Err(BrokerError::PeerNotAllowed),
                "{}",
                request.kind()
            );
        }
        for request in [&status, &halt, &resume] {
            assert_eq!(
                authorize(ROOT_UID, CORE, request),
                Ok(()),
                "{}",
                request.kind()
            );
        }
        let release: BrokerRequest = serde_json::from_value(serde_json::json!({
            "kind": "release", "request": {"environment": "simulation", "strategy_id": "a",
            "message_id": "1", "symbol": null, "side": null, "stated": false, "confirm": null}}))
        .unwrap();
        assert_eq!(authorize(ROOT_UID, CORE, &release), Ok(()));
        for peer in [CORE, CORE + 1] {
            let refused = Err(BrokerError::PeerNotAllowed);
            assert_eq!(authorize(peer, CORE, &release), refused);
        }
        for request in [&disable, &tighten, &set, &open, &mandate, &symbols, &trade] {
            assert_eq!(
                authorize(ROOT_UID, CORE, request),
                Err(BrokerError::PeerNotAllowed),
                "{}",
                request.kind()
            );
        }
    }

    #[test]
    fn status_never_contains_secrets() {
        let state = tempfile::tempdir().unwrap();
        let creds_dir = tempfile::tempdir().unwrap();
        creds::tests::write_weex(creds_dir.path(), creds::SIMULATION_CREDENTIAL);
        creds::tests::write_weex(creds_dir.path(), creds::PRODUCTION_CREDENTIAL);
        let broker = broker(state.path(), Some(creds_dir.path()), true, CORE);
        let line = execute(&broker, BrokerRequest::Status {}, now()).unwrap();
        let text = String::from_utf8(line.clone()).unwrap();
        for secret in FAKE_PARTS {
            assert!(!text.contains(secret), "{text}");
            assert!(!text.contains(&secret[secret.len() - 8..]), "{text}");
        }
        let value = reply(&line);
        let ok = &value["ok"];
        assert_eq!(ok["live_enabled"], true);
        for env in ["simulation", "production"] {
            assert_eq!(ok[env]["halted"], true, "{env}");
            assert_eq!(ok[env]["available"], true, "{env}");
            assert_eq!(ok[env]["credentials"], true, "{env}");
            assert_eq!(ok[env]["halt_persisted"], true, "{env}");
            assert_eq!(ok[env]["reset"], false, "{env}");
        }
        assert_eq!(ok["issues"], serde_json::json!(["ledger_reset"]));
        assert_eq!(ok["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn missing_credentials_still_serve_status_and_halt() {
        let state = tempfile::tempdir().unwrap();
        let mut broker = broker(state.path(), None, false, CORE);
        broker.keys = None;
        let status = run(&broker, BrokerRequest::Status {});
        assert_eq!(
            status["ok"]["issues"],
            serde_json::json!([
                "credentials_missing",
                "trusted_keys_missing",
                "ledger_reset"
            ])
        );
        assert_eq!(status["ok"]["simulation"]["available"], false);
        assert_eq!(status["ok"]["production"]["available"], false);
        let halt = run(
            &broker,
            BrokerRequest::Halt {
                flatten: true,
                environment: None,
            },
        );
        let both = serde_json::json!({"halted": true, "flatten_pending": true, "persisted": true});
        assert_eq!(
            halt,
            serde_json::json!({"ok": {"simulation": both, "production": both}})
        );
        let (key, device_id, _) = device();
        let resume = sign(
            &key,
            device_id,
            ResumeGrant {
                environment: Environment::Simulation,
                expected_state_sha256: status["ok"]["simulation"]["halt_sha256"]
                    .as_str()
                    .unwrap()
                    .into(),
            },
            now(),
        );
        assert_eq!(
            run(&broker, BrokerRequest::Resume { signed: resume }),
            serde_json::json!({"error": {"code": "device_not_trusted"}})
        );
    }

    #[test]
    fn signed_flow_and_trading_requests_through_the_dispatch() {
        let state = tempfile::tempdir().unwrap();
        let broker = broker(state.path(), None, false, CORE);
        let (key, device_id, _) = device();
        let expires = crate::state::now_ms(now()) + 86_400_000;
        let live = mandate_grant("alpha", Environment::Production, expires, NO_STATE);
        let signed = sign(&key, device_id, live, now());
        assert_eq!(
            run(&broker, BrokerRequest::SetMandate { signed }),
            serde_json::json!({"error": {"code": "environment_not_enabled"}})
        );
        let sim = mandate_grant("alpha", Environment::Simulation, expires, NO_STATE);
        let signed = sign(&key, device_id, sim, now());
        let set = run(
            &broker,
            BrokerRequest::SetMandate {
                signed: signed.clone(),
            },
        );
        assert_eq!(set["ok"]["enabled"], true);
        assert_eq!(set["ok"]["environment"], "simulation");
        for (environment, code) in [
            ("simulation", "credentials_missing"),
            ("production", "environment_not_enabled"),
        ] {
            assert_eq!(
                run(&broker, open_request("alpha", environment)),
                serde_json::json!({"error": {"code": code}})
            );
        }
        let status = run(&broker, BrokerRequest::Status {});
        assert_eq!(status["ok"]["simulation"]["strategies"][0]["id"], "alpha");
        assert_eq!(
            status["ok"]["production"]["strategies"],
            serde_json::json!([])
        );
        assert_eq!(status["ok"]["simulation"]["halted"], true);

        let strategy_id: StrategyId = "alpha".to_string().try_into().unwrap();
        let mut looser = signed.operation.mandate.clone();
        looser.max_leverage = 10;
        let tighten = |mandate| BrokerRequest::Tighten {
            strategy_id: strategy_id.clone(),
            mandate,
        };
        assert_eq!(
            run(&broker, tighten(looser)),
            serde_json::json!({"error": {"code": "not_tighter"}})
        );
        let mut tighter = signed.operation.mandate.clone();
        tighter.max_leverage = 2;
        assert_eq!(run(&broker, tighten(tighter))["ok"]["enabled"], true);
        let disable = |environment| BrokerRequest::Disable {
            strategy_id: strategy_id.clone(),
            environment,
        };
        assert_eq!(
            run(&broker, disable(Environment::Production)),
            serde_json::json!({"error": {"code": "unknown_strategy"}})
        );
        assert_eq!(
            run(&broker, disable(Environment::Simulation))["ok"]["enabled"],
            false
        );
    }

    /// Each approval below carries the hash from the reply before it, so the
    /// signature check itself says whether that was the right one.
    #[test]
    fn the_mandate_reply_has_the_state_the_next_signature_needs() {
        let dir = tempfile::tempdir().unwrap();
        let broker = broker(dir.path(), None, false, 1000);
        let (key, device_id, _) = device();
        let strategy_id: StrategyId = "alpha".to_string().try_into().unwrap();
        let environment = Environment::Simulation;
        let send = |request, at| reply(&execute(&broker, request, at).unwrap_or_else(error_line));
        let read = |at| {
            let request = BrokerRequest::Mandate {
                strategy_id: strategy_id.clone(),
                environment,
            };
            let line = send(request, at)["ok"].clone();
            serde_json::from_value::<MandateReply>(line).unwrap()
        };
        let set = |expected: &str, at: OffsetDateTime| {
            let expires = crate::state::now_ms(at + time::Duration::hours(1));
            let grant = mandate_grant("alpha", environment, expires, expected);
            let signed = sign(&key, device_id, grant, at);
            send(BrokerRequest::SetMandate { signed }, at)
        };
        let changed = serde_json::json!({"error": {"code": "state_changed"}});

        let none = read(now());
        assert_eq!(none.mandate, None);
        assert_eq!(none.mandate_sha256, NO_STATE);
        let status = set(&none.mandate_sha256, now());
        let stored = read(now());
        assert!(stored.mandate.is_some());
        assert_eq!(status["ok"]["mandate_sha256"], *stored.mandate_sha256);

        let disable = BrokerRequest::Disable {
            strategy_id: strategy_id.clone(),
            environment,
        };
        assert_eq!(send(disable, now())["ok"]["enabled"], false);
        let disabled = read(now());
        assert_eq!(disabled.mandate, stored.mandate);
        assert_eq!(set(&stored.mandate_sha256, now()), changed);
        assert_eq!(set(&disabled.mandate_sha256, now())["ok"]["enabled"], true);

        let later = now() + time::Duration::hours(2);
        let expired = read(later);
        let expires = expired.mandate.unwrap().expires_at_ms;
        assert!(expires < crate::state::now_ms(later));
        assert_eq!(set(NO_STATE, later), changed);
        assert_eq!(set(&expired.mandate_sha256, later)["ok"]["enabled"], true);
    }

    #[test]
    fn both_environments_run_side_by_side() {
        let state = tempfile::tempdir().unwrap();
        let creds_dir = tempfile::tempdir().unwrap();
        creds::tests::write_weex(creds_dir.path(), creds::SIMULATION_CREDENTIAL);
        creds::tests::write_weex(creds_dir.path(), creds::PRODUCTION_CREDENTIAL);
        let broker = broker(state.path(), Some(creds_dir.path()), true, CORE);
        let (key, device_id, _) = device();
        let expires = crate::state::now_ms(now()) + 86_400_000;
        for environment in [Environment::Simulation, Environment::Production] {
            let grant = mandate_grant("alpha", environment, expires, NO_STATE);
            let signed = sign(&key, device_id, grant, now());
            let set = run(&broker, BrokerRequest::SetMandate { signed });
            assert_eq!(set["ok"]["enabled"], true, "{environment:?}");
        }
        let disable = BrokerRequest::Disable {
            strategy_id: "alpha".to_string().try_into().unwrap(),
            environment: Environment::Production,
        };
        assert_eq!(run(&broker, disable)["ok"]["enabled"], false);
        let halt = BrokerRequest::Halt {
            flatten: false,
            environment: Some(Environment::Production),
        };
        run(&broker, halt);
        let status = run(&broker, BrokerRequest::Status {});
        let ok = &status["ok"];
        assert_eq!(ok["simulation"]["strategies"][0]["enabled"], true);
        assert_eq!(ok["production"]["strategies"][0]["enabled"], false);
        assert_eq!(
            ok["production"]["strategies"][0]["environment"],
            "production"
        );
        // Resuming simulation alone leaves production halted.
        let resume = ResumeGrant {
            environment: Environment::Simulation,
            expected_state_sha256: ok["simulation"]["halt_sha256"].as_str().unwrap().into(),
        };
        let resumed = run(
            &broker,
            BrokerRequest::Resume {
                signed: sign(&key, device_id, resume, now()),
            },
        );
        assert_eq!(resumed["ok"]["simulation"]["halted"], false);
        assert_eq!(resumed["ok"]["production"]["halted"], true);
    }

    #[test]
    fn an_empty_pinned_key_file_counts_as_missing() {
        let state = tempfile::tempdir().unwrap();
        let mut broker = broker(state.path(), None, false, CORE);
        broker.keys = PinnedKeys::parse(b"# no devices\n");
        let status = run(&broker, BrokerRequest::Status {});
        assert_eq!(
            status["ok"]["issues"],
            serde_json::json!([
                "credentials_missing",
                "trusted_keys_missing",
                "ledger_reset"
            ])
        );
    }

    async fn ask(socket: &Path, line: &[u8]) -> Vec<u8> {
        let mut stream = UnixStream::connect(socket).await.unwrap();
        let _ = stream.write_all(line).await;
        let _ = stream.shutdown().await;
        let mut reply = Vec::new();
        let _ = stream.read_to_end(&mut reply).await;
        reply
    }

    #[tokio::test]
    async fn socket_framing_and_peer_gate() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        fs::create_dir(&state).unwrap();
        let socket = dir.path().join("broker.sock");
        let uid = unsafe { libc::geteuid() };
        let start = |core_uid| {
            let listener = bind(&socket).unwrap();
            let broker = Arc::new(broker(&state, None, false, core_uid));
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let task = tokio::spawn(serve(listener, broker, async {
                let _ = stopped.await;
            }));
            (stop, task)
        };

        let (stop, task) = start(uid);
        assert_eq!(fs::metadata(&socket).unwrap().mode() & 0o777, 0o660);
        let status = reply(&ask(&socket, b"{\"kind\":\"status\"}\n").await);
        assert_eq!(status["ok"]["simulation"]["halted"], true);
        for bad in [
            b"{\"kind\":\"place_order\"}\n".to_vec(),
            b"{\"kind\":\"status\"}".to_vec(),
            [
                b"{\"kind\":\"status\",\"pad\":\"".to_vec(),
                vec![b'x'; MAX_REQUEST_BYTES],
                b"\"}\n".to_vec(),
            ]
            .concat(),
        ] {
            assert_eq!(
                reply(&ask(&socket, &bad).await),
                serde_json::json!({"error": {"code": "invalid_request"}})
            );
        }
        stop.send(()).unwrap();
        task.await.unwrap().unwrap();

        // A caller that is neither Core nor root gets no answer at all
        // (unless the test itself runs as root).
        if uid != ROOT_UID {
            let (stop, task) = start(uid.wrapping_add(1));
            assert!(ask(&socket, b"{\"kind\":\"status\"}\n").await.is_empty());
            stop.send(()).unwrap();
            task.await.unwrap().unwrap();
        }
    }
}
