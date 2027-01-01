//! Credentials from systemd `LoadCredential=` and the live-trading gate.
//!
//! The unit loads the simulation key directory as `weex-sim`, which systemd
//! exposes as `weex-sim_key`, `weex-sim_secret` and `weex-sim_passphrase`,
//! and the pinned device keys as `trusted_device_keys`. Live trading needs
//! both `JARVIS_COPIER_LIVE_ENABLED=true` and a `weex-live` credential
//! directory, which only a host drop-in adds. Without both, the live
//! credentials are never read and no production client exists.
//!
//! Missing or invalid credentials never stop the broker: Status and Halt keep
//! working, and Status reports what is missing.

use std::{
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use jarvis_weex::{Client, Credentials, Environment};
use zeroize::Zeroizing;

use crate::{signed::PinnedKeys, PerEnvironment};

pub const LIVE_ENABLED_ENV: &str = "JARVIS_COPIER_LIVE_ENABLED";
pub const SIMULATION_CREDENTIAL: &str = "weex-sim";
pub const PRODUCTION_CREDENTIAL: &str = "weex-live";
pub const TRUSTED_KEYS_CREDENTIAL: &str = "trusted_device_keys";
const PARTS: [&str; 3] = ["key", "secret", "passphrase"];
const MAX_SECRET_BYTES: u64 = 1024;

/// Exchange clients the broker may use. `production` is `Some` only when
/// live trading is enabled on the host and live credentials load.
pub struct Clients {
    pub simulation: Option<Client>,
    pub production: Option<Client>,
    /// All three credential files exist (contents not implied valid).
    pub present: PerEnvironment,
}

impl Clients {
    pub fn available(&self) -> PerEnvironment {
        PerEnvironment {
            simulation: self.simulation.is_some(),
            production: self.production.is_some(),
        }
    }

    /// See [`Client::is_key_refused`].
    pub fn key_refused(&self) -> PerEnvironment {
        let refused = |client: &Option<Client>| client.as_ref().is_some_and(Client::is_key_refused);
        PerEnvironment {
            simulation: refused(&self.simulation),
            production: refused(&self.production),
        }
    }
}

/// Only the exact value `true` enables live trading.
pub fn live_enabled(value: Option<&str>) -> bool {
    value == Some("true")
}

/// Build the clients from `$CREDENTIALS_DIRECTORY` (`None` when systemd
/// passed none). Blocking file I/O: call once at startup.
pub fn build_clients(dir: Option<&Path>, live_enabled: bool) -> Clients {
    let present = |name| dir.is_some_and(|dir| has_weex_files(dir, name));
    let present = PerEnvironment {
        simulation: present(SIMULATION_CREDENTIAL),
        production: present(PRODUCTION_CREDENTIAL),
    };
    let client = |environment, name| {
        let credentials = load_weex(dir?, name)?;
        Client::new(environment, credentials)
            .map_err(|error| tracing::error!(%error, "WEEX client setup failed"))
            .ok()
    };
    Clients {
        simulation: client(Environment::Simulation, SIMULATION_CREDENTIAL),
        // The live gate: without the host setting the live files are not
        // even opened.
        production: if live_enabled {
            client(Environment::Production, PRODUCTION_CREDENTIAL)
        } else {
            None
        },
        present,
    }
}

/// The pinned device keys, or `None` when missing or invalid.
pub fn load_pinned_keys(dir: Option<&Path>) -> Option<PinnedKeys> {
    let raw = read_credential(
        &dir?.join(TRUSTED_KEYS_CREDENTIAL),
        crate::signed::MAX_PINNED_KEYS_BYTES,
    )?;
    let keys = PinnedKeys::parse(&raw);
    if keys.is_none() {
        tracing::error!("pinned device key file rejected");
    }
    keys
}

fn has_weex_files(dir: &Path, name: &str) -> bool {
    PARTS
        .iter()
        .all(|part| dir.join(format!("{name}_{part}")).is_file())
}

fn load_weex(dir: &Path, name: &str) -> Option<Credentials> {
    let [key, secret, passphrase] = PARTS.map(|part| {
        let raw = read_credential(&dir.join(format!("{name}_{part}")), MAX_SECRET_BYTES)?;
        let text = std::str::from_utf8(&raw).ok()?;
        // The value is copied once into a String that Credentials zeroizes.
        Some(text.trim_end_matches(['\n', '\r']).to_string())
    });
    let credentials = Credentials::new(key?, secret?, passphrase?);
    // The error names the part, never its value.
    credentials
        .map_err(|error| tracing::error!(credential = name, %error, "WEEX credential rejected"))
        .ok()
}

/// A regular file (not a symlink) of at most `max` bytes that only its owner
/// can read, or root:root 0440, which is how a systemd credentials mount
/// grants the service user read access through an ACL.
fn read_credential(path: &Path, max: u64) -> Option<Zeroizing<Vec<u8>>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    let mode = meta.mode() & 0o7777;
    let private = mode & 0o077 == 0 || (meta.uid() == 0 && meta.gid() == 0 && mode == 0o440);
    if !meta.is_file() || !private || meta.len() > max {
        tracing::error!(file = %path.display(), "credential file rejected");
        return None;
    }
    let mut raw = Zeroizing::new(Vec::with_capacity(meta.len() as usize + 1));
    file.take(max + 1).read_to_end(&mut raw).ok()?;
    (raw.len() as u64 <= max).then_some(raw)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub(crate) const FAKE_PARTS: [&str; 3] = [
        "fake-key-AAAA1111",
        "fake-secret-BBBB2222",
        "fake-pass-CCCC3333",
    ];

    pub(crate) fn write_weex(dir: &Path, name: &str) {
        for (part, value) in PARTS.iter().zip(FAKE_PARTS) {
            let path = dir.join(format!("{name}_{part}"));
            fs::write(&path, format!("{value}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        }
    }

    #[test]
    fn live_gate_needs_the_setting_and_live_credentials() {
        let empty = tempfile::tempdir().unwrap();
        let both = tempfile::tempdir().unwrap();
        write_weex(both.path(), SIMULATION_CREDENTIAL);
        write_weex(both.path(), PRODUCTION_CREDENTIAL);
        let live_only = tempfile::tempdir().unwrap();
        write_weex(live_only.path(), PRODUCTION_CREDENTIAL);

        let clients = build_clients(Some(both.path()), false);
        assert!(clients.simulation.is_some());
        assert!(clients.production.is_none());
        assert!(clients.present.production);

        let clients = build_clients(Some(empty.path()), true);
        assert!(clients.production.is_none() && clients.simulation.is_none());
        assert_eq!(clients.present, PerEnvironment::default());
        assert!(build_clients(None, true).production.is_none());

        let clients = build_clients(Some(both.path()), true);
        assert_eq!(
            clients.production.as_ref().map(Client::environment),
            Some(Environment::Production)
        );
        assert_eq!(
            clients.simulation.as_ref().map(Client::environment),
            Some(Environment::Simulation)
        );
        let clients = build_clients(Some(live_only.path()), true);
        assert!(clients.simulation.is_none() && clients.production.is_some());

        for value in [None, Some(""), Some("1"), Some("TRUE"), Some("true ")] {
            assert!(!live_enabled(value), "{value:?}");
        }
        assert!(live_enabled(Some("true")));
    }

    #[test]
    fn unsafe_or_partial_credentials_are_not_used() {
        let dir = tempfile::tempdir().unwrap();
        write_weex(dir.path(), SIMULATION_CREDENTIAL);
        let secret = dir.path().join("weex-sim_secret");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(build_clients(Some(dir.path()), false).simulation.is_none());

        fs::remove_file(&secret).unwrap();
        std::os::unix::fs::symlink(dir.path().join("weex-sim_key"), &secret).unwrap();
        assert!(build_clients(Some(dir.path()), false).simulation.is_none());

        fs::remove_file(&secret).unwrap();
        let clients = build_clients(Some(dir.path()), false);
        assert!(clients.simulation.is_none() && !clients.present.simulation);

        fs::write(&secret, "has space\n").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        let clients = build_clients(Some(dir.path()), false);
        assert!(clients.simulation.is_none() && clients.present.simulation);

        fs::write(&secret, "x".repeat(MAX_SECRET_BYTES as usize + 1)).unwrap();
        assert!(build_clients(Some(dir.path()), false).simulation.is_none());
    }

    #[test]
    fn pinned_keys_load_from_the_credential_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_pinned_keys(Some(dir.path())).is_none());
        assert!(load_pinned_keys(None).is_none());
        let path = dir.path().join(TRUSTED_KEYS_CREDENTIAL);
        let device = uuid::Uuid::from_bytes([4; 16]);
        fs::write(&path, format!("{device} {}\n", "ab".repeat(32))).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(load_pinned_keys(Some(dir.path()))
            .unwrap()
            .get(device)
            .is_some());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, "not a key line\n").unwrap();
        assert!(load_pinned_keys(Some(dir.path())).is_none());
    }
}
