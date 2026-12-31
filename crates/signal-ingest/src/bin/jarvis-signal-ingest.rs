//! Discord message ingest: the only process that holds the Discord token.
//! systemd delivers it with `LoadCredential=`; Core and root reach the
//! service only through its peer-uid checked Unix socket.
//!
//! Environment:
//! - `JARVIS_SIGNAL_INGEST_CORE_PEER`: Core's user name or uid.
//! - `CREDENTIALS_DIRECTORY` (set by systemd, optional): `discord-token`.
//! - `STATE_DIRECTORY` (set by systemd): defaults to `/var/lib/jarvis-signal-ingest`.
//! - `JARVIS_SIGNAL_INGEST_SOCKET` (optional): socket path.

use std::{ffi::CString, path::PathBuf, process::ExitCode, sync::Arc};

use jarvis_signal_ingest::{
    creds,
    discord::Discord,
    gateway::{self, Shared},
    server, DEFAULT_SOCKET, DEFAULT_STATE_DIR,
};
use tokio::signal::unix::{signal, SignalKind};

#[tokio::main]
async fn main() -> ExitCode {
    jarvis_signal_ingest::init_logging();
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "signal ingest stopped");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    // No core dumps or same-uid ptrace of a process holding the token.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err("cannot mark the service non-dumpable".into());
    }
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        return Err("jarvis-signal-ingest must not run as root".into());
    }
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let core_uid = resolve_uid(
        &env("JARVIS_SIGNAL_INGEST_CORE_PEER").ok_or("JARVIS_SIGNAL_INGEST_CORE_PEER missing")?,
    )?;
    if core_uid == 0 || core_uid == uid {
        return Err("Core peer must be another non-root user".into());
    }
    let socket = PathBuf::from(env("JARVIS_SIGNAL_INGEST_SOCKET").unwrap_or(DEFAULT_SOCKET.into()));
    let state_dir = PathBuf::from(env("STATE_DIRECTORY").unwrap_or(DEFAULT_STATE_DIR.into()));
    let credentials = env("CREDENTIALS_DIRECTORY").map(PathBuf::from);
    if !socket.is_absolute()
        || !state_dir.is_absolute()
        || credentials.as_ref().is_some_and(|dir| !dir.is_absolute())
    {
        return Err("socket, state and credential paths must be absolute".into());
    }

    let discord = creds::load_token(credentials.as_deref())
        .map(Discord::new)
        .transpose()?;
    let (channels, state_reset) = server::load_channels(&state_dir);
    let listener = server::bind(&socket).map_err(|e| format!("bind ingest socket: {e}"))?;
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    tracing::info!(
        core_uid,
        token = discord.is_some(),
        channels = channels.len(),
        "signal ingest ready"
    );
    let shared = Arc::new(Shared::new(discord, channels, state_dir, state_reset));
    let gateway = tokio::spawn(gateway::run(shared.clone()));
    let shutdown = async {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    };
    let served = tokio::select! {
        served = server::serve(listener, shared, core_uid, shutdown) => {
            served.map_err(|e| format!("ingest socket failed: {e}"))
        }
        // A gateway that ended normally (no token, or refused) leaves Status up.
        error = async {
            match gateway.await {
                Ok(()) => std::future::pending().await,
                Err(error) => error,
            }
        } => Err(format!("gateway task failed: {error}")),
    };
    let _ = std::fs::remove_file(&socket);
    served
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
