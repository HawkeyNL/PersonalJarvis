//! WEEX signal-copier broker: the only process that holds the WEEX API keys.
//! systemd delivers them with `LoadCredential=`; Core and the root CLI reach
//! the broker only through its peer-uid checked Unix socket.
//!
//! Environment:
//! - `JARVIS_COPIER_BROKER_CORE_PEER`: Core's user name or uid.
//! - `CREDENTIALS_DIRECTORY` (set by systemd, optional): `trusted_device_keys`,
//!   `weex-sim_{key,secret,passphrase}` and, with live trading enabled,
//!   `weex-live_{key,secret,passphrase}`. Simulation and production run side
//!   by side; each works without the other's credentials.
//! - `STATE_DIRECTORY` (set by systemd): defaults to `/var/lib/jarvis-copier-broker`.
//! - `JARVIS_COPIER_LIVE_ENABLED` (optional): only `true` enables live trading.
//! - `JARVIS_COPIER_BROKER_SOCKET` (optional): socket path.

use std::{
    ffi::CString,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use jarvis_copier_broker::{
    creds,
    exec::Desk,
    server::{self, Broker},
    state::Store,
    DEFAULT_SOCKET, DEFAULT_STATE_DIR,
};
use jarvis_copier_risk::Environment;
use tokio::signal::unix::{signal, SignalKind};

#[tokio::main]
async fn main() {
    jarvis_observability::init(true);
    let code = match run().await {
        Ok(()) => 0,
        Err(error) => {
            tracing::error!(%error, "copier broker stopped");
            1
        }
    };
    // Not a return: dropping the runtime would wait for an order sequence
    // that `serve` already gave up on. The next start reconciles it.
    std::process::exit(code)
}

async fn run() -> Result<(), String> {
    // No core dumps or same-uid ptrace of a process holding credentials.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err("cannot mark the broker non-dumpable".into());
    }
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        return Err("jarvis-copier-broker must not run as root".into());
    }
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let core_uid = resolve_uid(
        &env("JARVIS_COPIER_BROKER_CORE_PEER").ok_or("JARVIS_COPIER_BROKER_CORE_PEER missing")?,
    )?;
    if core_uid == 0 || core_uid == uid {
        return Err("Core peer must be another non-root user".into());
    }
    let socket = PathBuf::from(env("JARVIS_COPIER_BROKER_SOCKET").unwrap_or(DEFAULT_SOCKET.into()));
    let state_dir = PathBuf::from(env("STATE_DIRECTORY").unwrap_or(DEFAULT_STATE_DIR.into()));
    let credentials = env("CREDENTIALS_DIRECTORY").map(PathBuf::from);
    if !socket.is_absolute()
        || !state_dir.is_absolute()
        || credentials.as_ref().is_some_and(|dir| !dir.is_absolute())
    {
        return Err("socket, state and credential paths must be absolute".into());
    }
    let live_enabled = creds::live_enabled(env(creds::LIVE_ENABLED_ENV).as_deref());

    let now = time::OffsetDateTime::now_utc();
    let mut store =
        Store::open(&state_dir, uid, now).map_err(|e| format!("open broker state: {e}"))?;
    let mut desk = |environment| {
        Desk::open(&state_dir, uid, environment, &mut store, now)
            .map_err(|e| format!("open broker ledger: {e}"))
    };
    let simulation = desk(Environment::Simulation)?;
    let production = desk(Environment::Production)?;
    let keys = creds::load_pinned_keys(credentials.as_deref());
    simulation.check_signers(&mut store.simulation, keys.as_ref(), now);
    production.check_signers(&mut store.production, keys.as_ref(), now);
    let clients = creds::build_clients(credentials.as_deref(), live_enabled);
    let available = clients.available();
    let halt = store.halt_reply();
    let broker = Arc::new(Broker {
        store: Mutex::new(store),
        keys,
        clients,
        live_enabled,
        core_uid,
        simulation,
        production,
        requests: Default::default(),
    });

    let listener = server::bind(&socket).map_err(|e| format!("bind broker socket: {e}"))?;
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    tracing::info!(
        core_uid,
        live_enabled,
        simulation = available.simulation,
        production = available.production,
        trusted_keys = broker.keys.is_some(),
        simulation_halted = halt.simulation.halted,
        production_halted = halt.production.halted,
        "copier broker ready"
    );
    let shutdown = async {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    };
    let served = server::serve(listener, broker, shutdown).await;
    let _ = std::fs::remove_file(&socket);
    served.map_err(|e| format!("broker socket failed: {e}"))
}

/// A numeric uid or a user name. Called once at startup: `getpwnam` is not
/// reentrant.
fn resolve_uid(entry: &str) -> Result<u32, String> {
    if entry.bytes().all(|b| b.is_ascii_digit()) {
        return entry
            .parse()
            .map_err(|_| format!("invalid peer uid {entry}"));
    }
    let name = CString::new(entry).map_err(|_| "invalid peer user".to_string())?;
    let found = unsafe { libc::getpwnam(name.as_ptr()) };
    if found.is_null() {
        return Err(format!("unknown peer user {entry}"));
    }
    Ok(unsafe { (*found).pw_uid })
}
