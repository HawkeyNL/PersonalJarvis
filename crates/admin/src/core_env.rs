//! Core's protected configuration file (`/etc/jarvis/core.env`): the checked
//! read and atomic write shared by `jarvis laya` and `jarvis env`.

use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{fchown, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

use anyhow::{ensure, Context, Result};

/// Core's protected configuration: a root-owned 0640 regular file.
pub(crate) struct CoreEnv {
    pub(crate) bytes: Vec<u8>,
    pub(crate) gid: u32,
}

/// Opens without following a symlink and refuses anything but a regular file
/// owned by `owner`, mode 0640, at most 64 KiB.
pub(crate) fn read(path: &Path, owner: u32) -> Result<CoreEnv> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .context("open protected Core configuration")?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == owner
            && metadata.mode() & 0o777 == 0o640
            && metadata.len() <= 64 * 1024,
        "protected Core configuration has unsafe ownership, permissions or size"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(CoreEnv {
        bytes,
        gid: metadata.gid(),
    })
}

/// For each physical line, whether systemd's EnvironmentFile parser starts a
/// new assignment there (not inside a multi-line quoted value or a backslash
/// continuation). `None` when the file ends inside such a value.
pub(crate) fn assignment_starts(bytes: &[u8]) -> Option<Vec<bool>> {
    let odd_backslashes =
        |line: &[u8]| line.iter().rev().take_while(|byte| **byte == b'\\').count() % 2 == 1;
    // `Some(b'\\')` is a continued unquoted value, otherwise the open quote.
    let mut open: Option<u8> = None;
    let mut starts = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        starts.push(open.is_none());
        let rest = match open {
            Some(b'\\') => {
                open = odd_backslashes(line).then_some(b'\\');
                continue;
            }
            Some(quote) => {
                open = Some(quote);
                line
            }
            None => {
                let trimmed = line.trim_ascii_start();
                let Some(index) = trimmed.iter().position(|byte| *byte == b'=') else {
                    continue;
                };
                if trimmed.starts_with(b"#") || trimmed.starts_with(b";") {
                    continue;
                }
                let value = trimmed[index + 1..].trim_ascii_start();
                match value.first() {
                    Some(quote @ (b'\'' | b'"')) => {
                        open = Some(*quote);
                        &value[1..]
                    }
                    _ => {
                        open = odd_backslashes(value).then_some(b'\\');
                        continue;
                    }
                }
            }
        };
        let quote = open.unwrap_or_default();
        let mut escaped = false;
        for byte in rest {
            if escaped {
                escaped = false;
            } else if quote == b'"' && *byte == b'\\' {
                escaped = true;
            } else if *byte == quote {
                open = None;
                break;
            }
        }
    }
    open.is_none().then_some(starts)
}

/// Same-directory temporary file, fsync, rename and directory fsync.
pub(crate) fn write_atomic(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    owner: Option<(u32, u32)>,
) -> Result<()> {
    let parent = path.parent().context("path has no parent")?;
    let mut file = tempfile::Builder::new()
        .prefix(".jarvis.")
        .tempfile_in(parent)
        .with_context(|| format!("create temporary file beside {}", path.display()))?;
    if let Some((uid, gid)) = owner {
        fchown(file.as_file(), Some(uid), Some(gid))?;
    }
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("replace {}", path.display()))?;
    File::open(parent)?.sync_all()?;
    Ok(())
}
