//! The Discord token from systemd `LoadCredential=`.

use std::{
    fmt, fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use zeroize::Zeroizing;

pub const TOKEN_CREDENTIAL: &str = "discord-token";
const MAX_TOKEN_BYTES: usize = 256;
const MIN_TOKEN_BYTES: usize = 20;

/// Full access to the owner's Discord account. Zeroized on drop, never
/// printed.
pub struct Token(Zeroizing<String>);

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(redacted)")
    }
}

impl Token {
    /// One printable ASCII word; the exact format is Discord's business.
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let raw = raw.trim_ascii_end();
        let valid = (MIN_TOKEN_BYTES..=MAX_TOKEN_BYTES).contains(&raw.len())
            && raw
                .iter()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'));
        let text = std::str::from_utf8(raw).ok().filter(|_| valid)?;
        Some(Self(Zeroizing::new(text.to_owned())))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

/// `None` when the credential is absent, empty, unsafe or malformed.
/// Blocking file I/O: call once at startup.
pub fn load_token(dir: Option<&Path>) -> Option<Token> {
    let raw = read_credential(&dir?.join(TOKEN_CREDENTIAL))?;
    let token = Token::parse(&raw);
    if token.is_none() {
        tracing::error!("Discord token credential is empty or malformed");
    }
    token
}

/// Same rule as the copier broker: a regular file (not a symlink) only its
/// owner can read, or root:root 0440, which is how a systemd credentials
/// mount grants the service user read access through an ACL.
fn read_credential(path: &Path) -> Option<Zeroizing<Vec<u8>>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    let mode = meta.mode() & 0o7777;
    let private = mode & 0o077 == 0 || (meta.uid() == 0 && meta.gid() == 0 && mode == 0o440);
    // Room for a trailing newline.
    let max = MAX_TOKEN_BYTES as u64 + 2;
    if !meta.is_file() || !private || meta.len() > max {
        tracing::error!("Discord token credential file rejected");
        return None;
    }
    let mut raw = Zeroizing::new(Vec::with_capacity(max as usize + 1));
    file.take(max).read_to_end(&mut raw).ok()?;
    Some(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn token_loads_only_from_a_private_well_formed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TOKEN_CREDENTIAL);
        assert!(load_token(None).is_none());
        assert!(load_token(Some(dir.path())).is_none());
        let write = |content: &str, mode| {
            let _ = fs::remove_file(&path);
            fs::write(&path, content).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            load_token(Some(dir.path()))
        };
        let good = "fake-token-for-tests-0001";
        let token = write(&format!("{good}\n"), 0o400).unwrap();
        assert_eq!(token.expose(), good);
        assert_eq!(format!("{token:?}"), "Token(redacted)");
        assert!(write(good, 0o644).is_none());
        for bad in [
            "",
            "\n",
            "short",
            "Bot fake-token-for-tests-0001",
            &"x".repeat(MAX_TOKEN_BYTES + 1),
            &"x".repeat(5000),
        ] {
            assert!(write(bad, 0o400).is_none(), "{}", bad.len());
        }
        fs::remove_file(&path).unwrap();
        let real = dir.path().join("real");
        fs::write(&real, good).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o400)).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert!(load_token(Some(dir.path())).is_none());
    }
}
