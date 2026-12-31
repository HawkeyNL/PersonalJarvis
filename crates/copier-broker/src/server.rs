//! The broker side of the socket: peer-uid gate, bounded framing, the fixed
//! request dispatch and one audit line per connection.

use std::{
    fs,
    future::Future,
    io::Write as _,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::Serialize;
use time::OffsetDateTime;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{OwnedSemaphorePermit, Semaphore},
};

use crate::{
    creds::Clients, signed::PinnedKeys, state::Store, BrokerError, BrokerRequest, Issue, Reply,
    StatusReply, MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
};

/// Audit log target: one line per connection, never a key, signature or
/// request content.
const AUDIT: &str = "jarvis_copier_broker::audit";
const MAX_CONNECTIONS: usize = 8;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// One state change: a verify and one fsynced write.
const EXECUTE_TIMEOUT: Duration = Duration::from_secs(10);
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
}

impl Broker {
    fn status(&self) -> StatusReply {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let state = store.state();
        let mut issues = Vec::new();
        if self.clients.simulation.is_none() {
            issues.push(Issue::CredentialsMissing);
        }
        if self.keys.as_ref().is_none_or(PinnedKeys::is_empty) {
            issues.push(Issue::TrustedKeysMissing);
        }
        if store.was_reset() {
            issues.push(Issue::StateReset);
        }
        StatusReply {
            version: env!("CARGO_PKG_VERSION").into(),
            halted: state.halt.halted,
            flatten_pending: state.halt.flatten_pending,
            halt_sha256: hex::encode(state.halt_sha256()),
            live_enabled: self.live_enabled,
            environments: self.clients.available(),
            credentials: self.clients.present,
            issues,
            strategies: store.strategies(),
        }
    }
}

/// Root (the `jarvis` CLI) may read the status and halt or resume the
/// copier, even while Core is down; only Core may change mandates.
pub fn authorize(peer_uid: u32, core_uid: u32, request: &BrokerRequest) -> Result<(), BrokerError> {
    let root_allowed = matches!(
        request,
        BrokerRequest::Status {} | BrokerRequest::Halt { .. } | BrokerRequest::Resume { .. }
    );
    if peer_uid == core_uid || (peer_uid == ROOT_UID && root_allowed) {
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

/// Serve until `shutdown` resolves, then wait up to [`DRAIN_TIMEOUT`] for
/// requests in flight. An accept error ends the loop (systemd restarts).
pub async fn serve(
    listener: UnixListener,
    broker: Arc<Broker>,
    shutdown: impl Future<Output = ()>,
) -> std::io::Result<()> {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    tokio::pin!(shutdown);
    let result = loop {
        let stream = tokio::select! {
            () = &mut shutdown => break Ok(()),
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => break Err(error),
            },
        };
        // The kernel-reported peer uid is the only authority; nothing in the
        // request can claim an identity.
        let peer_uid = stream.peer_cred().ok().map(|cred| cred.uid());
        let Some(peer_uid) = peer_uid.filter(|uid| *uid == broker.core_uid || *uid == ROOT_UID)
        else {
            tracing::warn!(target: AUDIT, peer_uid, outcome = "peer_refused", "copier broker request");
            continue;
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            // Best effort and non-blocking (the std socket keeps O_NONBLOCK).
            if let Ok(mut stream) = stream.into_std() {
                let _ = stream.write(&error_line(BrokerError::Busy));
            }
            tracing::warn!(target: AUDIT, peer_uid, outcome = "busy", "copier broker request");
            continue;
        };
        let broker = broker.clone();
        tokio::spawn(handle(stream, broker, peer_uid, permit));
    };
    // New clients are refused at once instead of waiting in the backlog.
    drop(listener);
    let drained = tokio::time::timeout(DRAIN_TIMEOUT, slots.acquire_many(MAX_CONNECTIONS as u32));
    if drained.await.is_err() {
        tracing::warn!(target: AUDIT, "copier broker stopped with requests in flight");
    }
    result
}

/// The permit moves into the blocking task, so a state change stuck on the
/// disk keeps its slot after the reply timed out.
async fn handle(
    stream: UnixStream,
    broker: Arc<Broker>,
    peer_uid: u32,
    permit: OwnedSemaphorePermit,
) {
    let started = Instant::now();
    let (read, mut write) = stream.into_split();
    let request = read_request(read).await;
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
            // State changes do blocking file I/O.
            Ok(()) => tokio::time::timeout(
                EXECUTE_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    execute(&broker, request, OffsetDateTime::now_utc())
                }),
            )
            .await
            .map_err(|_| BrokerError::Timeout)
            .and_then(|joined| joined.unwrap_or(Err(BrokerError::StateUnavailable))),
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

/// The fixed dispatch. Runs on a blocking thread: state changes fsync.
pub fn execute(
    broker: &Broker,
    request: BrokerRequest,
    now: OffsetDateTime,
) -> Result<Vec<u8>, BrokerError> {
    let store = || broker.store.lock().unwrap_or_else(|e| e.into_inner());
    let keys = broker.keys.as_ref();
    match request {
        BrokerRequest::Status {} => encode(broker.status()),
        BrokerRequest::Halt { flatten } => encode(store().halt(flatten, now)),
        BrokerRequest::Resume { signed } => encode(store().resume(&signed, keys, now)?),
        BrokerRequest::SetMandate { signed } => {
            let production = broker.clients.production.is_some();
            encode(store().set_mandate(&signed, keys, production, now)?)
        }
        BrokerRequest::Tighten {
            strategy_id,
            mandate,
        } => encode(store().tighten(&strategy_id, &mandate, now)?),
        BrokerRequest::Disable { strategy_id } => encode(store().disable(&strategy_id, now)?),
        BrokerRequest::Open { .. } | BrokerRequest::Followup { .. } => {
            Err(BrokerError::NotImplemented)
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
    use jarvis_copier_risk::Environment;

    const CORE: u32 = 1234;

    fn now() -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }

    fn broker(state: &Path, creds: Option<&Path>, live: bool, core_uid: u32) -> Broker {
        fs::set_permissions(state, fs::Permissions::from_mode(0o700)).unwrap();
        Broker {
            // Opened before the test signs: fresh stores refuse approvals
            // issued within the clock skew of their start.
            store: Mutex::new(
                Store::open(
                    state,
                    unsafe { libc::geteuid() },
                    now() - time::Duration::minutes(1),
                )
                .unwrap(),
            ),
            keys: Some(device().2),
            clients: creds::build_clients(creds, live),
            live_enabled: live,
            core_uid,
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

    #[test]
    fn peer_allowlist() {
        let status = BrokerRequest::Status {};
        let halt = BrokerRequest::Halt { flatten: false };
        let disable: BrokerRequest =
            serde_json::from_str(r#"{"kind":"disable","strategy_id":"a"}"#).unwrap();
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
        let open: BrokerRequest =
            serde_json::from_str(r#"{"kind":"open","strategy_id":"a"}"#).unwrap();
        for request in [&status, &halt, &resume, &disable, &tighten, &set, &open] {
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
        for request in [&disable, &tighten, &set, &open] {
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
        assert_eq!(ok["halted"], true);
        assert_eq!(ok["live_enabled"], true);
        assert_eq!(ok["environments"]["production"], true);
        assert_eq!(ok["credentials"]["simulation"], true);
        assert_eq!(ok["issues"], serde_json::json!(["state_reset"]));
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
            serde_json::json!(["credentials_missing", "trusted_keys_missing", "state_reset"])
        );
        assert_eq!(status["ok"]["environments"]["simulation"], false);
        let halt = run(&broker, BrokerRequest::Halt { flatten: true });
        assert_eq!(
            halt,
            serde_json::json!({"ok": {"halted": true, "flatten_pending": true, "persisted": true}})
        );
        let (key, device_id, _) = device();
        let resume = sign(
            &key,
            device_id,
            ResumeGrant {
                expected_state_sha256: status["ok"]["halt_sha256"].as_str().unwrap().into(),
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
        let open: BrokerRequest =
            serde_json::from_str(r#"{"kind":"open","strategy_id":"alpha"}"#).unwrap();
        assert_eq!(
            run(&broker, open),
            serde_json::json!({"error": {"code": "not_implemented"}})
        );
        let followup: BrokerRequest =
            serde_json::from_str(r#"{"kind":"followup","strategy_id":"alpha"}"#).unwrap();
        assert_eq!(
            run(&broker, followup),
            serde_json::json!({"error": {"code": "not_implemented"}})
        );
        let status = run(&broker, BrokerRequest::Status {});
        assert_eq!(status["ok"]["strategies"][0]["id"], "alpha");
        assert_eq!(status["ok"]["halted"], true);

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
        let disable = BrokerRequest::Disable {
            strategy_id: strategy_id.clone(),
        };
        assert_eq!(run(&broker, disable)["ok"]["enabled"], false);
    }

    #[test]
    fn an_empty_pinned_key_file_counts_as_missing() {
        let state = tempfile::tempdir().unwrap();
        let mut broker = broker(state.path(), None, false, CORE);
        broker.keys = PinnedKeys::parse(b"# no devices\n");
        let status = run(&broker, BrokerRequest::Status {});
        assert_eq!(
            status["ok"]["issues"],
            serde_json::json!(["credentials_missing", "trusted_keys_missing", "state_reset"])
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
        assert_eq!(status["ok"]["halted"], true);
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
