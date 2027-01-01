//! Client for the local `jarvis-copier-broker`, which holds the WEEX keys and
//! the limits. One connection per request over its peer-uid checked socket.
//!
//! [`Request`] is everything Core can send: reads, a halt, the two requests an
//! owner device signs, and the entries, follow-ups and cancels after a stop
//! that only the workers make.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jarvis_copier_protocol::{
    BrokerError, Environment, FollowupReply, FollowupRequest, HaltReply, HaltState, Link,
    MandateGrant, MandateReply, MessageId, OpenReply, OpenRequest, Reply, ResumeGrant, StatusReply,
    StrategyId, StrategyStatus, SymbolsReply, TradeReply, TradeStatus, MAX_REPLY_BYTES,
    MAX_REQUEST_BYTES,
};
use jarvis_signal_template::Action;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::value::RawValue;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{oneshot, Mutex, Semaphore};
use tokio::time::{sleep, timeout, Instant};

/// Above the 10 s the broker gives each request here, so it answers first.
const ANSWER_LIMIT: Duration = Duration::from_secs(12);
/// Above the 45 s the broker gives an order or a follow-up.
const ORDER_ANSWER_LIMIT: Duration = Duration::from_secs(50);
/// To connect and hand over an order.
const HAND_OVER_LIMIT: Duration = Duration::from_secs(1);
/// For a free slot; nothing is sent without one.
const SLOT_WAIT: Duration = Duration::from_secs(5);
/// Connections for reads and signed requests, of the 8 the broker gives Core.
/// Halts take none of these, nor do entries, follow-ups and cancels: each has
/// its own worker with at most one at a time.
const SLOTS: usize = 2;
/// A request that timed out may still hold its connection slot in the broker,
/// so ours stays taken too.
/// A halt gets in without one, but entries and their cancels share those slots
/// with the reads here.
// ponytail: a guess, as the broker does not tell when such a request ends.
const STUCK: Duration = Duration::from_secs(120);
/// The contract list comes from WEEX and rarely changes.
const SYMBOLS_FRESH: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerFailure {
    /// Nothing was sent: no socket, or not served by the broker's account.
    Unreachable,
    /// Sent, but without a usable answer: it may have been carried out.
    Unknown,
    TimedOut,
    Refused(BrokerError),
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Request<'a> {
    Status {},
    Halt {
        flatten: bool,
        environment: Option<Environment>,
    },
    Resume {
        signed: &'a RawValue,
    },
    SetMandate {
        signed: &'a RawValue,
    },
    Mandate {
        strategy_id: &'a StrategyId,
        environment: Environment,
    },
    Symbols {
        environment: Environment,
    },
    Trade {
        strategy_id: &'a StrategyId,
        environment: Environment,
        message_id: &'a MessageId,
        followup_id: Option<&'a MessageId>,
    },
    Open {
        request: &'a OpenRequest,
    },
    Followup {
        request: &'a FollowupRequest,
    },
}

/// What Core sends for every trade of a stopped channel. `Link::Delete` lets
/// the broker carry out nothing but a cancel, which leaves the position and
/// its exits alone.
fn stop_cancel(
    strategy_id: StrategyId,
    environment: Environment,
    target_message_id: MessageId,
    id: MessageId,
    posted_at_ms: u64,
) -> FollowupRequest {
    FollowupRequest {
        strategy_id,
        environment,
        message_id: id,
        posted_at_ms,
        target_message_id,
        link: Link::Delete,
        actions: vec![Action::Cancel],
    }
}

/// The answer to an order that was handed over.
pub struct OpenAnswer {
    stream: UnixStream,
    strategy_id: StrategyId,
    message_id: MessageId,
}

impl OpenAnswer {
    pub async fn wait(self) -> Result<OpenReply, BrokerFailure> {
        let reply = timeout(ORDER_ANSWER_LIMIT, receive(self.stream))
            .await
            .unwrap_or(Err(BrokerFailure::TimedOut))?;
        let ours = match &reply {
            OpenReply::Accepted { trade } | OpenReply::Duplicate { trade } => {
                is_of(trade, &self.strategy_id, &self.message_id)
            }
            OpenReply::Rejected { .. } => true,
        };
        confirm(ours, reply)
    }
}

/// The answer to a follow-up that was handed over.
pub struct FollowupAnswer {
    stream: UnixStream,
    strategy_id: StrategyId,
    target: MessageId,
}

impl FollowupAnswer {
    pub async fn wait(self) -> Result<FollowupReply, BrokerFailure> {
        let reply = timeout(ORDER_ANSWER_LIMIT, receive(self.stream))
            .await
            .unwrap_or(Err(BrokerFailure::TimedOut))?;
        let ours = match &reply {
            FollowupReply::Applied { trade, .. } => is_of(trade, &self.strategy_id, &self.target),
            _ => true,
        };
        confirm(ours, reply)
    }
}

/// Whether a trade is the one that was asked about. An answer about another
/// one says nothing.
fn is_of(trade: &TradeStatus, strategy_id: &StrategyId, message_id: &MessageId) -> bool {
    (&trade.strategy_id, &trade.message_id) == (strategy_id, message_id)
}

type Listed = Option<(Instant, Vec<String>)>;

pub struct BrokerClient {
    socket: PathBuf,
    uid: u32,
    slots: Arc<Semaphore>,
    /// Per environment. Locked during a read, so only one runs at a time.
    symbols: Mutex<[Listed; 2]>,
}

impl BrokerClient {
    /// `uid` is the broker's service uid: a socket served by any other
    /// process is refused before anything is sent.
    pub fn new(socket: impl Into<PathBuf>, uid: u32) -> Self {
        Self {
            socket: socket.into(),
            uid,
            slots: Arc::new(Semaphore::new(SLOTS)),
            symbols: Mutex::default(),
        }
    }

    pub async fn status(&self) -> Result<StatusReply, BrokerFailure> {
        self.call(&Request::Status {}).await
    }

    /// Never waits for another request. Safe to repeat. An answer that does
    /// not confirm it is [`BrokerFailure::Unknown`], as for every request here
    /// that changes something.
    pub async fn halt(
        &self,
        environment: Option<Environment>,
        flatten: bool,
    ) -> Result<HaltReply, BrokerFailure> {
        let request = Request::Halt {
            flatten,
            environment,
        };
        let reply: HaltReply = self.call(&request).await?;
        let confirmed = |state: &HaltState| state.halted && (state.flatten_pending || !flatten);
        confirm(asked(&reply, environment).iter().all(confirmed), reply)
    }

    /// `signed` goes to the broker as it is; the broker checks it.
    pub async fn resume(
        &self,
        signed: &RawValue,
        grant: &ResumeGrant,
    ) -> Result<HaltReply, BrokerFailure> {
        let reply: HaltReply = self.call(&Request::Resume { signed }).await?;
        confirm(!state_of(&reply, grant.environment).halted, reply)
    }

    /// `signed` goes to the broker as it is; the broker checks it.
    pub async fn set_mandate(
        &self,
        signed: &RawValue,
        grant: &MandateGrant,
    ) -> Result<StrategyStatus, BrokerFailure> {
        let set: StrategyStatus = self.call(&Request::SetMandate { signed }).await?;
        let asked = (&grant.strategy_id, grant.mandate.environment);
        confirm(set.enabled && (&set.id, set.environment) == asked, set)
    }

    pub async fn mandate(
        &self,
        strategy_id: &StrategyId,
        environment: Environment,
    ) -> Result<MandateReply, BrokerFailure> {
        self.call(&Request::Mandate {
            strategy_id,
            environment,
        })
        .await
    }

    /// The contracts that can be copied; at most an hour old.
    pub async fn symbols(&self, environment: Environment) -> Result<Vec<String>, BrokerFailure> {
        let mut listed = self.symbols.lock().await;
        let listed = &mut listed[environment as usize];
        if let Some((at, symbols)) = listed {
            if at.elapsed() < SYMBOLS_FRESH {
                return Ok(symbols.clone());
            }
        }
        let reply: SymbolsReply = self.call(&Request::Symbols { environment }).await?;
        let symbols: Vec<String> = reply.symbols.into_iter().map(|s| s.symbol).collect();
        *listed = Some((Instant::now(), symbols.clone()));
        Ok(symbols)
    }

    /// What became of an entry, and whether `followup` on it was handled, from
    /// the broker's ledger.
    pub async fn trade(
        &self,
        strategy_id: &StrategyId,
        environment: Environment,
        message_id: &MessageId,
        followup: Option<&MessageId>,
    ) -> Result<TradeReply, BrokerFailure> {
        let request = Request::Trade {
            strategy_id,
            environment,
            message_id,
            followup_id: followup,
        };
        let reply: TradeReply = self.call(&request).await?;
        let trade = reply.trade.as_ref();
        confirm(
            trade.is_none_or(|trade| is_of(trade, strategy_id, message_id)),
            reply,
        )
    }

    /// Hand over an order. Short, because the caller holds the gate; the
    /// answer is waited for without it. Only after
    /// [`BrokerFailure::Unreachable`] was surely nothing sent.
    pub async fn open(&self, request: &OpenRequest) -> Result<OpenAnswer, BrokerFailure> {
        // Simulation only, also if a caller forgets.
        if request.environment != Environment::Simulation {
            return Err(BrokerFailure::Refused(BrokerError::EnvironmentNotEnabled));
        }
        let line = to_line(&Request::Open { request })?;
        timeout(HAND_OVER_LIMIT, send(&self.socket, self.uid, &line))
            .await
            .unwrap_or(Err(BrokerFailure::Unknown))
            .map(|stream| OpenAnswer {
                stream,
                strategy_id: request.strategy_id.clone(),
                message_id: request.message_id.clone(),
            })
    }

    /// Hand over a follow-up, as [`Self::open`] does an order. Safe to repeat
    /// with the same id.
    pub async fn followup(
        &self,
        request: &FollowupRequest,
    ) -> Result<FollowupAnswer, BrokerFailure> {
        // Simulation only, also if a caller forgets.
        if request.environment != Environment::Simulation {
            return Err(BrokerFailure::Refused(BrokerError::EnvironmentNotEnabled));
        }
        self.hand_over_followup(request).await
    }

    async fn hand_over_followup(
        &self,
        request: &FollowupRequest,
    ) -> Result<FollowupAnswer, BrokerFailure> {
        let line = to_line(&Request::Followup { request })?;
        timeout(HAND_OVER_LIMIT, send(&self.socket, self.uid, &line))
            .await
            .unwrap_or(Err(BrokerFailure::Unknown))
            .map(|stream| FollowupAnswer {
                stream,
                strategy_id: request.strategy_id.clone(),
                target: request.target_message_id.clone(),
            })
    }

    /// Cancel the resting entries of one trade, after a stop. Safe to repeat
    /// with the same `id`.
    pub async fn cancel_entries(
        &self,
        strategy_id: StrategyId,
        environment: Environment,
        target: MessageId,
        id: MessageId,
        posted_at_ms: u64,
    ) -> Result<FollowupReply, BrokerFailure> {
        let request = stop_cancel(strategy_id, environment, target, id, posted_at_ms);
        self.hand_over_followup(&request).await?.wait().await
    }

    async fn call<T>(&self, request: &Request<'_>) -> Result<T, BrokerFailure>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let line = to_line(request)?;
        let slot = match request {
            Request::Halt { .. } => None,
            _ => match timeout(SLOT_WAIT, self.slots.clone().acquire_owned()).await {
                Ok(Ok(slot)) => Some(slot),
                _ => return Err(BrokerFailure::Refused(BrokerError::Busy)),
            },
        };
        let (socket, uid) = (self.socket.clone(), self.uid);
        let (answer, answered) = oneshot::channel();
        // Goes on when the caller is gone: a halt must arrive, and the slot is
        // in use until the broker is done.
        tokio::spawn(async move {
            let exchange = async { receive(send(&socket, uid, &line).await?).await };
            let result = timeout(ANSWER_LIMIT, exchange)
                .await
                .unwrap_or(Err(BrokerFailure::TimedOut));
            let stuck = result.as_ref().err() == Some(&BrokerFailure::TimedOut);
            let _ = answer.send(result);
            if stuck && slot.is_some() {
                sleep(STUCK).await;
            }
            drop(slot);
        });
        answered.await.unwrap_or(Err(BrokerFailure::Unknown))
    }
}

/// The accounts a halt was asked for.
pub fn asked(reply: &HaltReply, environment: Option<Environment>) -> Vec<HaltState> {
    match environment {
        Some(environment) => vec![state_of(reply, environment)],
        None => vec![reply.simulation, reply.production],
    }
}

fn state_of(reply: &HaltReply, environment: Environment) -> HaltState {
    match environment {
        Environment::Simulation => reply.simulation,
        Environment::Production => reply.production,
    }
}

fn confirm<T>(confirmed: bool, reply: T) -> Result<T, BrokerFailure> {
    if confirmed {
        Ok(reply)
    } else {
        Err(BrokerFailure::Unknown)
    }
}

fn to_line(request: &Request<'_>) -> Result<Vec<u8>, BrokerFailure> {
    let invalid = BrokerFailure::Refused(BrokerError::InvalidRequest);
    let mut line = serde_json::to_vec(request).map_err(|_| invalid)?;
    // A relayed request could hold a line break between its fields.
    if line.contains(&b'\n') || line.len() >= MAX_REQUEST_BYTES {
        return Err(invalid);
    }
    line.push(b'\n');
    Ok(line)
}

async fn send(socket: &Path, uid: u32, line: &[u8]) -> Result<UnixStream, BrokerFailure> {
    let unreachable = |_| BrokerFailure::Unreachable;
    let mut stream = UnixStream::connect(socket).await.map_err(unreachable)?;
    if stream.peer_cred().map_err(unreachable)?.uid() != uid {
        return Err(BrokerFailure::Unreachable);
    }
    // A busy broker may answer and close before it reads the request.
    let _ = stream.write_all(line).await;
    Ok(stream)
}

async fn receive<T: DeserializeOwned>(stream: UnixStream) -> Result<T, BrokerFailure> {
    let mut reply = Vec::new();
    BufReader::new(stream.take(MAX_REPLY_BYTES as u64))
        .read_until(b'\n', &mut reply)
        .await
        .map_err(|_| BrokerFailure::Unknown)?;
    if reply.last() != Some(&b'\n') {
        return Err(BrokerFailure::Unknown);
    }
    match serde_json::from_slice(&reply).map_err(|_| BrokerFailure::Unknown)? {
        Reply::Ok(data) => Ok(data),
        Reply::Error(BrokerError::Timeout) => Err(BrokerFailure::TimedOut),
        Reply::Error(error) => Err(BrokerFailure::Refused(error)),
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;
    use jarvis_copier_protocol::{BrokerRequest, Mandate};
    use serde_json::{json, Value};
    use tokio::net::UnixListener;
    use tokio::sync::mpsc;

    use super::*;

    fn own_uid() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    fn halted() -> Value {
        let state = HaltState {
            halted: true,
            flatten_pending: false,
            persisted: true,
            ledger_too_new: false,
        };
        json!({"ok": HaltReply { simulation: state, production: state }})
    }

    /// A broker that reports every line it gets, answers a halt and the
    /// contract list, and never answers anything else.
    fn broker(dir: &std::path::Path) -> (Arc<BrokerClient>, mpsc::UnboundedReceiver<String>) {
        let socket = dir.join("broker.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (sent, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let sent = sent.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut line = String::new();
                    let _ = BufReader::new(read).read_line(&mut line).await;
                    let request: Value = serde_json::from_str(&line).unwrap_or_default();
                    let _ = sent.send(line);
                    let answer = match request["kind"].as_str() {
                        Some("halt") => halted(),
                        Some("symbols") => json!({"ok": {"symbols": [{
                            "symbol": "XAUTUSDT", "price_precision": 1,
                            "quantity_precision": 3, "min_order_size": "0.001",
                            "max_order_size": "10", "max_position_size": null,
                            "max_leverage": 20, "taker_fee": "0.0008",
                        }]}}),
                        _ => return std::future::pending().await,
                    };
                    let _ = write.write_all(format!("{answer}\n").as_bytes()).await;
                });
            }
        });
        (Arc::new(BrokerClient::new(socket, own_uid())), received)
    }

    /// Every request Core can make is one the broker knows. A new one has to be
    /// added here.
    #[test]
    fn every_request_is_known_to_the_broker() {
        let signed = |operation: Value| {
            serde_json::value::to_raw_value(&json!({
                "request_id": uuid::Uuid::nil(), "nonce_hex": "ab",
                "user_id": uuid::Uuid::nil(), "device_id": uuid::Uuid::nil(),
                "issued_at": "2027-01-01T00:00:00Z", "expires_at": "2027-01-01T00:01:00Z",
                "operation": operation, "signature_hex": "cd",
            }))
            .unwrap()
        };
        let environment = Environment::Simulation;
        let resume = signed(json!({"environment": environment, "expected_state_sha256": "ef"}));
        let mandate = signed(json!({
            "strategy_id": "dc-11", "expected_state_sha256": "ef",
            "mandate": Mandate::with_defaults(
                environment, 1, vec!["XAUTUSDT".into()],
            ),
        }));
        let strategy_id = &StrategyId::try_from("dc-11".to_string()).unwrap();
        let message = |id: &str| MessageId::try_from(id.to_string()).unwrap();
        let (message_id, strategy) = (&message("21"), strategy_id.clone());
        let order = serde_json::from_value(json!({
            "strategy_id": "dc-11", "environment": environment, "message_id": "21",
            "posted_at_ms": 1, "intent": {
                "instrument": "XAUTUSDT", "side": "buy", "entry": "market",
                "sl": "2400", "tps": ["2500"],
            },
        }));
        let order: OpenRequest = order.unwrap();
        let cancel = stop_cancel(strategy, environment, message("21"), message("stop_1"), 2);
        let requests = [
            Request::Trade {
                strategy_id,
                environment,
                message_id,
                followup_id: Some(message_id),
            },
            Request::Open { request: &order },
            Request::Followup { request: &cancel },
            Request::Status {},
            Request::Halt {
                flatten: true,
                environment: None,
            },
            Request::Resume { signed: &resume },
            Request::SetMandate { signed: &mandate },
            Request::Mandate {
                strategy_id,
                environment,
            },
            Request::Symbols { environment },
        ];
        for request in &requests {
            let kind = match request {
                Request::Status {} => "status",
                Request::Halt { .. } => "halt",
                Request::Resume { .. } => "resume",
                Request::SetMandate { .. } => "set_mandate",
                Request::Mandate { .. } => "mandate",
                Request::Symbols { .. } => "symbols",
                Request::Trade { .. } => "trade",
                Request::Open { .. } => "open",
                Request::Followup { .. } => "followup",
            };
            let line = serde_json::to_string(request).unwrap();
            let read: BrokerRequest = serde_json::from_str(&line).unwrap();
            assert_eq!(read.kind(), kind);
            if let BrokerRequest::Followup { request } = read {
                assert_eq!(request.actions, [Action::Cancel]);
                assert_eq!(request.link, Link::Delete);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_halt_passes_reads_that_hang() {
        let dir = tempfile::tempdir().unwrap();
        let (client, mut received) = broker(dir.path());
        let reads: Vec<_> = (0..4)
            .map(|_| {
                let client = client.clone();
                tokio::spawn(async move { client.status().await })
            })
            .collect();
        for _ in 0..SLOTS {
            assert!(received.recv().await.unwrap().contains("status"));
        }
        assert!(client.halt(None, false).await.unwrap().production.halted);
        assert!(received.recv().await.unwrap().contains("halt"));

        let mut failures = Vec::new();
        for read in reads {
            failures.push(read.await.unwrap().unwrap_err());
        }
        let busy = BrokerFailure::Refused(BrokerError::Busy);
        let count = |failure| failures.iter().filter(|f| **f == failure).count();
        assert_eq!((count(BrokerFailure::TimedOut), count(busy)), (SLOTS, 2));
        // The broker may still be at them, so no more are sent yet.
        assert_eq!(client.status().await, Err(busy));
        assert!(received.try_recv().is_err());
        sleep(STUCK).await;
        assert_eq!(client.status().await, Err(BrokerFailure::TimedOut));
        assert!(received.try_recv().unwrap().contains("status"));
    }

    #[tokio::test]
    async fn a_halt_arrives_after_its_caller_left() {
        let dir = tempfile::tempdir().unwrap();
        let (client, mut received) = broker(dir.path());
        // Polled once, then dropped.
        let halt = client.halt(Some(Environment::Production), true);
        assert!(halt.now_or_never().is_none());
        let sent: Value = serde_json::from_str(&received.recv().await.unwrap()).unwrap();
        assert_eq!(
            sent,
            json!({"kind": "halt", "flatten": true, "environment": "production"})
        );
    }

    #[tokio::test]
    async fn a_socket_of_another_account_gets_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (_, mut received) = broker(dir.path());
        let other = BrokerClient::new(dir.path().join("broker.sock"), own_uid() + 1);
        let failure = other.halt(None, true).await.unwrap_err();
        assert_eq!(failure, BrokerFailure::Unreachable);
        assert_eq!(received.recv().await.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn an_order_for_production_never_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let (client, mut received) = broker(dir.path());
        let order = |environment: &str| -> OpenRequest {
            serde_json::from_value(json!({
                "strategy_id": "dc-11", "environment": environment, "message_id": "21",
                "posted_at_ms": 1, "intent": {
                    "instrument": "XAUTUSDT", "side": "buy", "entry": "market",
                    "sl": "2400", "tps": ["2500"],
                },
            }))
            .unwrap()
        };
        let refused = client.open(&order("production")).await.err();
        let off = BrokerFailure::Refused(BrokerError::EnvironmentNotEnabled);
        assert_eq!(refused, Some(off));
        assert!(client.open(&order("simulation")).await.is_ok());
        let followup = |environment| {
            let id = |text: &str| MessageId::try_from(text.to_owned()).unwrap();
            let strategy = StrategyId::try_from("dc-11".to_owned()).unwrap();
            stop_cancel(strategy, environment, id("21"), id("22"), 1)
        };
        let refused = client.followup(&followup(Environment::Production)).await;
        assert_eq!(
            refused.err(),
            Some(BrokerFailure::Refused(BrokerError::EnvironmentNotEnabled))
        );
        assert!(client
            .followup(&followup(Environment::Simulation))
            .await
            .is_ok());
        // The first thing that arrives is the second order.
        assert!(received.recv().await.unwrap().contains("simulation"));
    }

    #[tokio::test]
    async fn an_answer_that_does_not_confirm_is_unknown() {
        use Environment::{Production, Simulation};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("broker.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (answers, mut next) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            while let Some(answer) = next.recv().await {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.write_all(format!("{answer}\n").as_bytes()).await;
            }
        });
        let client = BrokerClient::new(socket, own_uid());
        let answer = |reply: Value| answers.send(json!({ "ok": reply })).unwrap();
        let state = |halted, flatten_pending| HaltState {
            halted,
            flatten_pending,
            persisted: true,
            ledger_too_new: false,
        };
        let halts = |simulation, production| {
            answer(json!(HaltReply {
                simulation,
                production
            }));
        };

        let (on, off) = (state(true, false), state(false, false));
        for (environment, flatten, confirmed) in [
            (Some(Simulation), false, true),
            (Some(Production), false, false),
            (None, false, false),
            (Some(Simulation), true, false),
        ] {
            halts(on, off);
            let halted = client.halt(environment, flatten).await;
            assert_eq!(halted.is_ok(), confirmed, "{environment:?} {flatten}");
        }
        let signed = &serde_json::value::to_raw_value(&json!({})).unwrap();
        for (environment, confirmed) in [(Simulation, false), (Production, true)] {
            halts(on, off);
            let grant = ResumeGrant {
                environment,
                expected_state_sha256: String::new(),
            };
            let resumed = client.resume(signed, &grant).await;
            assert_eq!(resumed.is_ok(), confirmed, "{environment:?}");
        }
        let grant = MandateGrant {
            strategy_id: "dc-11".to_string().try_into().unwrap(),
            mandate: Mandate::with_defaults(Simulation, 1, vec!["XAUTUSDT".into()]),
            expected_state_sha256: String::new(),
        };
        for (id, environment, enabled, confirmed) in [
            ("dc-11", Simulation, true, true),
            ("dc-11", Simulation, false, false),
            ("dc-11", Production, true, false),
            ("dc-12", Simulation, true, false),
        ] {
            answer(json!({
                "id": id, "enabled": enabled, "environment": environment, "expires_at_ms": 1,
                "mandate_sha256": "", "disabled_reason": null,
            }));
            let set = client.set_mandate(signed, &grant).await;
            assert_eq!(set.is_ok(), confirmed, "{id} {environment:?} {enabled}");
        }
    }

    #[tokio::test]
    async fn an_answer_without_end_is_unknown() {
        for answer in [vec![b' '; MAX_REPLY_BYTES + 1], b"{\"ok\":".to_vec()] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("broker.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.write_all(&answer).await;
            });
            let client = BrokerClient::new(socket, own_uid());
            assert_eq!(client.status().await, Err(BrokerFailure::Unknown));
        }
    }

    #[tokio::test]
    async fn the_contract_list_is_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let (client, mut received) = broker(dir.path());
        for environment in [Environment::Simulation, Environment::Production] {
            for _ in 0..2 {
                assert_eq!(client.symbols(environment).await.unwrap(), ["XAUTUSDT"]);
            }
            assert!(received.try_recv().unwrap().contains("symbols"));
            assert!(received.try_recv().is_err());
        }
    }
}
