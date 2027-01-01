//! Host-local device administration. No TCP listener or HTTP route exists.
use crate::{
    audit::record_security_event, copier::gate::Gate, notify::Notifier, realtime::Hub, AppState,
};
use anyhow::{bail, Context};
use jarvis_identity::{
    surreal::local_devices::{self, LocalRootPeer},
    IdentityError, User,
};
use jarvis_privileged::local_devices::{
    DeviceRequest, READ_TIME, REQUEST_LIMIT, RESPONSE_LIMIT, SOCKET_PATH, WORK_TIME,
};
use serde_json::{json, Value};
use std::{
    fs,
    future::Future,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    time::timeout,
};
use uuid::Uuid;

pub fn start(state: AppState) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let parent = fs::symlink_metadata("/run/jarvis-core-admin")
        .context("systemd-managed local administration runtime directory unavailable")?;
    if !parent.is_dir() || parent.uid() != unsafe { libc::geteuid() } || parent.mode() & 0o077 != 0
    {
        bail!("unsafe local administration runtime directory");
    }
    match fs::symlink_metadata(SOCKET_PATH) {
        Ok(info) if info.file_type().is_socket() && info.uid() == parent.uid() => {
            fs::remove_file(SOCKET_PATH)?
        }
        Ok(_) => bail!("unsafe local administration socket"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(SOCKET_PATH)?;
    fs::set_permissions(SOCKET_PATH, fs::Permissions::from_mode(0o600))?;
    Ok(tokio::spawn(async move {
        let permits = Arc::new(Semaphore::new(4));
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                continue;
            };
            let state = state.clone();
            tokio::spawn(async move {
                let _permit = permit;
                // Logs deliberately exclude the request, peer PID, names, and
                // database errors; operation outcomes have a separate audit.
                if handle(stream, &state).await.is_err() {
                    tracing::warn!("local device administration connection denied or unavailable");
                }
            });
        }
    }))
}

async fn handle(mut stream: UnixStream, state: &AppState) -> anyhow::Result<()> {
    // Check kernel identity before allocating/parsing even a bounded request.
    LocalRootPeer::authenticate(&stream).map_err(|_| anyhow::anyhow!("root peer required"))?;
    let request = timeout(READ_TIME, read_request(&mut stream)).await??;
    let peer = LocalRootPeer::authenticate(&stream)?;
    let result = timeout(WORK_TIME, execute(state, &peer, request)).await?;
    timeout(READ_TIME, respond(&mut stream, result)).await?
}

async fn respond(stream: &mut UnixStream, result: anyhow::Result<Value>) -> anyhow::Result<()> {
    let response = match result {
        Ok(value) => json!({"ok":true,"data":value}),
        Err(_) => {
            json!({"ok":false,"error":"device operation refused; refresh state and verify the selected request"})
        }
    };
    let mut encoded = serde_json::to_vec(&response)?;
    if encoded.len() >= RESPONSE_LIMIT {
        bail!("local device response too large");
    }
    encoded.push(b'\n');
    stream.write_all(&encoded).await?;
    Ok(())
}

async fn read_request(reader: impl tokio::io::AsyncRead + Unpin) -> anyhow::Result<DeviceRequest> {
    let mut bytes = Vec::new();
    BufReader::new(reader.take((REQUEST_LIMIT + 1) as u64))
        .read_until(b'\n', &mut bytes)
        .await?;
    if bytes.last() != Some(&b'\n') {
        bail!("incomplete or oversized local device request");
    }
    DeviceRequest::parse(&bytes).map_err(anyhow::Error::msg)
}

async fn execute(
    state: &AppState,
    peer: &LocalRootPeer<'_>,
    request: DeviceRequest,
) -> anyhow::Result<Value> {
    let owner = jarvis_identity::first_user(&state.db).await?;
    // Recovery events name the request; it is not secret.
    let (failure, detail) = match &request {
        DeviceRequest::RecoveryConfirm { request_id } => (
            "local.account.recovery.confirm",
            Some(request_id.to_string()),
        ),
        DeviceRequest::RecoveryDeny { request_id } => {
            ("local.account.recovery.deny", Some(request_id.to_string()))
        }
        _ => ("local.device.mutation", None),
    };
    let result = match request {
        DeviceRequest::List {} => {
            let mut devices = Vec::new();
            if let Some(owner) = owner {
                for device in jarvis_identity::list_active_devices(&state.db, owner.id).await? {
                    // Public, not secret: the root CLI pins it after the owner
                    // checks its fingerprint (`jarvis devices trust`).
                    let public_key =
                        jarvis_identity::active_device_public_key(&state.db, owner.id, device.id)
                            .await
                            .ok()
                            .map(hex::encode);
                    let mut device = serde_json::to_value(device)?;
                    device["public_key"] = json!(public_key);
                    devices.push(device);
                }
            }
            return Ok(json!({"devices":devices}));
        }
        DeviceRequest::Pending {} => {
            let pending = match owner {
                Some(owner) => {
                    jarvis_identity::pending_pairing_requests(&state.db, owner.id).await?
                }
                None => vec![],
            };
            // Never return candidate nonce/key bytes or account credentials.
            return Ok(
                json!({"requests": pending.into_iter().map(|r| json!({"id":r.id,"name":r.candidate_name,"platform":r.candidate_platform,"fingerprint":r.candidate_fingerprint,"expires_at":r.expires_at.unix_timestamp(),
                    "ip":r.details.ip,"user_agent":r.details.user_agent,"app_version":r.details.app_version,"model":r.details.model})).collect::<Vec<_>>()}),
            );
        }
        DeviceRequest::Approve {
            request_id,
            fingerprint,
        } => local_devices::approve(&state.db, peer, request_id, &fingerprint)
            .await
            .map(|(d, key)| {
                (
                    "local.device.approve",
                    json!({"device_id":d.id,"public_key":hex::encode(key)}),
                )
            }),
        DeviceRequest::Deny { request_id } => local_devices::deny(&state.db, peer, request_id)
            .await
            .map(|()| ("local.device.deny", json!({"status":"denied"}))),
        DeviceRequest::Revoke { device_id } => {
            let revocation = local_devices::revoke(&state.db, peer, device_id);
            let gate = state.copier.as_ref().map(|copier| &copier.gate);
            revoke(
                gate,
                &state.realtime,
                &state.notifier,
                device_id,
                revocation,
            )
            .await
            .map(|answer| ("local.device.revoke", answer))
        }
        DeviceRequest::RecoveryStatus {} => {
            return Ok(
                json!({"requests": local_devices::pending_recoveries(&state.db, peer).await?}),
            );
        }
        DeviceRequest::RecoveryConfirm { request_id } => {
            local_devices::confirm_recovery(&state.db, peer, request_id)
                .await
                .map(|owner| {
                    state.realtime.disconnect_owner(owner.id, None);
                    (
                        "local.account.recovery.confirm",
                        json!({"status":"confirmed"}),
                    )
                })
        }
        DeviceRequest::RecoveryDeny { request_id } => {
            local_devices::deny_recovery(&state.db, peer, request_id)
                .await
                .map(|()| ("local.account.recovery.deny", json!({"status":"denied"})))
        }
    };
    match result {
        Ok((action, value)) => {
            record_security_event(state, None, action, "ok", detail.as_deref()).await;
            Ok(value)
        }
        Err(error) => {
            record_security_event(state, None, failure, "denied", detail.as_deref()).await;
            Err(error.into())
        }
    }
}

/// The device may have approved a copier config, so an entry that is leaving
/// goes first, if that does not take too long.
async fn revoke(
    gate: Option<&Gate>,
    realtime: &Hub,
    notifier: &Notifier,
    device_id: Uuid,
    revocation: impl Future<Output = Result<User, IdentityError>>,
) -> Result<Value, IdentityError> {
    let (revoked, settled) = match gate {
        Some(gate) => gate.revoking(revocation).await,
        None => (revocation.await, true),
    };
    let owner = revoked?;
    realtime.disconnect_owner(owner.id, Some(device_id));
    let mut answer = json!({"status":"revoked"});
    if !settled {
        crate::routes::account::revoked_unsettled(notifier, owner.id, &mut answer);
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Root's revocation is done, and answered within what the CLI waits, also
    /// when an entry keeps leaving.
    #[tokio::test(start_paused = true)]
    async fn a_revocation_is_not_cut_off_by_an_entry_that_is_leaving() {
        let (gate, hub, notifier) = (Gate::default(), Hub::default(), Notifier::default());
        let written = std::cell::Cell::new(false);
        let now = time::OffsetDateTime::UNIX_EPOCH;
        let revoke = |gate| {
            let revocation = async {
                written.set(true);
                Ok(User {
                    id: Uuid::nil(),
                    display_name: "owner".into(),
                    status: "active".into(),
                    created_at: now,
                    updated_at: now,
                })
            };
            let work = revoke(gate, &hub, &notifier, Uuid::nil(), revocation);
            timeout(WORK_TIME, work)
        };
        let plain = json!({"status":"revoked"});
        assert_eq!(revoke(None).await.unwrap().unwrap(), plain);
        assert_eq!(revoke(Some(&gate)).await.unwrap().unwrap(), plain);

        let _leaving = gate.enter().await;
        written.set(false);
        let answer = revoke(Some(&gate)).await.unwrap().unwrap();
        assert!(written.get());
        assert_eq!(answer["status"], "revoked");
        assert!(answer["warning"]
            .as_str()
            .unwrap()
            .contains("is revoked, but"));
        assert!(jarvis_privileged::local_devices::ANSWER_TIME >= READ_TIME + WORK_TIME + READ_TIME);
    }

    #[tokio::test]
    async fn framing_is_bounded_complete_and_strict() {
        assert_eq!(
            read_request(&b"{\"operation\":\"list\"}\n"[..])
                .await
                .unwrap(),
            DeviceRequest::List {}
        );
        for input in [
            b"{\"operation\":\"list\"}".to_vec(),
            b"{\"operation\":\"list\",\"uid\":0}\n".to_vec(),
            vec![b' '; REQUEST_LIMIT + 100],
        ] {
            assert!(read_request(input.as_slice()).await.is_err());
        }
    }
}
