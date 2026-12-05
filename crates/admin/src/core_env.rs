//! Core's protected configuration file (`/etc/jarvis/core.env`): the checked
//! read and atomic write shared by `jarvis laya` and `jarvis env`, and the
//! `jarvis env merge` and `jarvis env tidy` commands.
//!
//! Merge only inserts Jarvis-owned comment lines from the release's
//! `core.env.template`; it never changes, uncomments or removes a line. Tidy
//! reorders the file in template order after a masked diff and a
//! confirmation. Output and errors name keys and line numbers, never values.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{IsTerminal, Read, Write},
    ops::Range,
    os::unix::fs::{fchown, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::Subcommand;
use jarvis_config::env_template::{self, Entry, Item, Template, JARVIS_PREFIX, SECTION_PREFIX};

use crate::{confirm, mutation_lock, CONFIG_LOCK};

const CORE_ENV: &str = "/etc/jarvis/core.env";
const DEFAULT_TEMPLATE: &str = "/opt/jarvis/current/core.env.template";
const UPDATER_LOCK: &str = "/run/jarvis-updater.lock";
const MAX_BYTES: u64 = 64 * 1024;
const BACKUP_PREFIX: &str = "core.env.bak-";
const KEEP_BACKUPS: usize = 5;
const OTHER: &str = "#: ── Other (not read by Core) ──";
const OWNER_NOTES: &str = "#: ── Owner notes ──";

#[derive(Debug, Subcommand)]
pub(crate) enum EnvCommand {
    /// Add settings missing from core.env as commented, off lines. Never
    /// changes, uncomments or removes a line.
    Merge {
        #[arg(long, default_value = DEFAULT_TEMPLATE)]
        template: PathBuf,
    },
    /// Rewrite core.env in template order after a masked diff and a
    /// confirmation. With --check: a read-only report without values.
    Tidy {
        #[arg(long)]
        check: bool,
        #[arg(long, default_value = DEFAULT_TEMPLATE)]
        template: PathBuf,
    },
}

/// Fixed production paths. Only tests construct another layout.
struct Layout {
    core_env: PathBuf,
    owner: u32,
    backup_group: u32,
}

pub(crate) fn run(command: EnvCommand, json: bool) -> Result<()> {
    ensure!(!json, "--json is not supported for env commands");
    let layout = Layout {
        core_env: CORE_ENV.into(),
        owner: 0,
        backup_group: 0,
    };
    match command {
        EnvCommand::Merge { template } => {
            let template = load_template(&template, layout.owner)?;
            let _config = mutation_lock(CONFIG_LOCK)?;
            println!("{}", merge(&layout, &template)?);
        }
        EnvCommand::Tidy {
            check: true,
            template,
        } => {
            let (report, complete) = check(&layout, &load_template(&template, layout.owner)?);
            print!("{report}");
            ensure!(complete, "core.env needs attention");
        }
        EnvCommand::Tidy {
            check: false,
            template,
        } => {
            ensure!(
                std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
                "jarvis env tidy needs a terminal; --check is the read-only report"
            );
            let template = load_template(&template, layout.owner)?;
            let _config = mutation_lock(CONFIG_LOCK)?;
            let _updater = mutation_lock(UPDATER_LOCK)?;
            let message = tidy(&layout, &template, |diff| {
                print!("{diff}");
                confirm("Apply?")
            })?;
            println!("{message}");
        }
    }
    Ok(())
}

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
            && metadata.len() <= MAX_BYTES,
        "protected Core configuration has unsafe ownership, permissions or size"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(CoreEnv {
        bytes,
        gid: metadata.gid(),
    })
}

/// Whether a line ends in an escaping (odd) run of backslashes.
fn odd_backslashes(line: &[u8]) -> bool {
    line.iter().rev().take_while(|byte| **byte == b'\\').count() % 2 == 1
}

/// For each physical line, whether systemd's EnvironmentFile parser starts a
/// new assignment there (not inside a multi-line quoted value or a backslash
/// continuation). `None` when the file ends inside such a value or text
/// follows a closing quote.
pub(crate) fn assignment_starts(bytes: &[u8]) -> Option<Vec<bool>> {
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
        for (index, byte) in rest.iter().enumerate() {
            if escaped {
                escaped = false;
            } else if quote == b'"' && *byte == b'\\' {
                escaped = true;
            } else if *byte == quote {
                // systemd keeps reading the value after a closing quote: a
                // second quote or a trailing `\` continues it on the next
                // line. Only trailing blanks keep the split unambiguous.
                if !rest[index + 1..].iter().all(|b| matches!(b, b' ' | b'\t')) {
                    return None;
                }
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

/// The release's template: a regular file of `owner`, not group or world
/// writable.
fn load_template(path: &Path, owner: u32) -> Result<Template> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open template {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == owner
            && metadata.mode() & 0o022 == 0
            && metadata.len() <= MAX_BYTES,
        "the template has unsafe ownership, permissions or size"
    );
    let mut text = String::new();
    file.read_to_string(&mut text)
        .context("read the template")?;
    env_template::parse(&text).map_err(|error| anyhow!(error))
}

#[derive(Debug, PartialEq)]
enum Kind {
    Blank,
    /// A `#:` line: Jarvis-owned, regenerated by tidy.
    Jarvis,
    Comment,
    CommentedKey(String),
    Assignment(String),
}

/// A blank line, a comment, or one assignment with its quoted or continued
/// lines. `text` has no trailing newline; `end` is the byte offset after it.
struct Unit {
    text: String,
    end: usize,
    kind: Kind,
}

/// An environment variable name; `upper_only` for names in comments, so
/// that prose such as `# note=...` stays a plain comment.
fn env_key(name: &str, upper_only: bool) -> bool {
    let word = |byte: u8| {
        byte == b'_'
            || byte.is_ascii_digit()
            || byte.is_ascii_uppercase()
            || (!upper_only && byte.is_ascii_lowercase())
    };
    name.bytes()
        .next()
        .is_some_and(|first| !first.is_ascii_digit())
        && name.bytes().all(word)
}

fn classify(line: &str) -> Result<Kind, &'static str> {
    if line.trim().is_empty() {
        return Ok(Kind::Blank);
    }
    if line.starts_with(['#', ';']) && odd_backslashes(line.as_bytes()) {
        // systemd before v254 continues such a comment onto the next line.
        return Err("a comment ending in a backslash");
    }
    if line.starts_with(JARVIS_PREFIX) {
        return Ok(Kind::Jarvis);
    }
    if let Some(rest) = line.strip_prefix('#').or_else(|| line.strip_prefix(';')) {
        return Ok(match rest.trim_start().split_once('=') {
            Some((key, _)) if env_key(key, true) => Kind::CommentedKey(key.to_string()),
            _ => Kind::Comment,
        });
    }
    if line.starts_with(char::is_whitespace) {
        return Err("leading whitespace");
    }
    if line.starts_with("export ") {
        return Err("an `export` prefix");
    }
    match line.split_once('=') {
        Some((key, _)) if env_key(key, false) => Ok(Kind::Assignment(key.to_string())),
        _ => Err("neither a comment nor KEY=value"),
    }
}

/// Scripts such as jarvis-models.sh `source` core.env with bash. Refuses what
/// bash would split into lines differently from systemd, so an insertion
/// between units never lands inside a value for either reader.
fn shell_safe(value: &str, unquoted: bool) -> Result<(), &'static str> {
    if value.contains("$(") || value.contains('`') {
        return Err("a backtick or `$(` in a value");
    }
    if unquoted && value.contains(['\'', '"']) {
        return Err("a quote inside an unquoted value");
    }
    Ok(())
}

/// Splits core.env into units, refusing what the installer's `^KEY=` checks
/// and systemd could read differently.
fn units(bytes: &[u8]) -> Result<Vec<Unit>> {
    let text = std::str::from_utf8(bytes).map_err(|_| anyhow!("core.env is not UTF-8"))?;
    if let Some(index) = text.find('\r') {
        let line = text[..index].matches('\n').count() + 1;
        bail!("core.env line {line} has a carriage return (CRLF); convert the file to LF by hand");
    }
    let starts = assignment_starts(bytes).context(
        "core.env ends inside a quoted or continued value, or has text after a closing quote",
    )?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let mut units: Vec<Unit> = Vec::new();
    let mut active = HashSet::new();
    let mut end = 0;
    let mut unquoted = false;
    for (index, (line, start)) in body.split('\n').zip(starts).enumerate() {
        let number = index + 1;
        end = (end + line.len() + 1).min(text.len());
        if !start {
            let Some(unit) = units.last_mut() else {
                bail!("core.env starts inside a value");
            };
            shell_safe(line, unquoted).map_err(|why| anyhow!("core.env line {number}: {why}"))?;
            unit.text.push('\n');
            unit.text.push_str(line);
            unit.end = end;
            continue;
        }
        let kind = classify(line).map_err(|why| anyhow!("core.env line {number}: {why}"))?;
        if let Kind::Assignment(key) = &kind {
            ensure!(
                active.insert(key.clone()),
                "core.env line {number}: duplicate {key}"
            );
            let value = &line[key.len() + 1..];
            unquoted = !value.starts_with(['\'', '"']);
            shell_safe(value, unquoted).map_err(|why| anyhow!("core.env line {number}: {why}"))?;
        }
        units.push(Unit {
            text: line.to_string(),
            end,
            kind,
        });
    }
    Ok(units)
}

/// Keys that are set, commented (`# KEY=`) or have a secret pointer.
fn present(units: &[Unit]) -> HashSet<&str> {
    units
        .iter()
        .filter_map(|unit| match &unit.kind {
            Kind::Assignment(key) | Kind::CommentedKey(key) => Some(key.as_str()),
            Kind::Jarvis => unit
                .text
                .strip_prefix("#: secret ")
                .and_then(|rest| rest.split_once(" -> "))
                .map(|(key, _)| key),
            _ => None,
        })
        .collect()
}

fn missing<'a>(template: &'a Template, units: &[Unit]) -> Vec<&'a Item> {
    let present = present(units);
    template
        .items
        .iter()
        .filter(|item| !matches!(item.entry, Entry::Retired { .. }))
        .filter(|item| !present.contains(item.entry.name()))
        .collect()
}

fn missing_names(template: &Template, units: &[Unit]) -> Vec<String> {
    missing(template, units)
        .iter()
        .map(|item| item.entry.name().to_string())
        .collect()
}

fn push_lines<'a>(out: &mut String, lines: impl IntoIterator<Item = &'a str>) {
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
}

/// An item's `#:` lines and its template line.
fn render(item: &Item, out: &mut String) {
    push_lines(
        out,
        item.notes.iter().chain([&item.line]).map(String::as_str),
    );
}

fn assignments(units: &[Unit]) -> Vec<&str> {
    units
        .iter()
        .filter(|unit| matches!(unit.kind, Kind::Assignment(_)))
        .map(|unit| unit.text.as_str())
        .collect()
}

/// After the last non-blank unit of the section with this exact header.
fn section_end(units: &[Unit], header: &str) -> Option<usize> {
    let start = units
        .iter()
        .position(|unit| unit.kind == Kind::Jarvis && unit.text == header)?;
    let mut end = units[start].end;
    for unit in &units[start + 1..] {
        if unit.kind == Kind::Jarvis && unit.text.starts_with(SECTION_PREFIX) {
            break;
        }
        if unit.kind != Kind::Blank {
            end = unit.end;
        }
    }
    Some(end)
}

/// The new bytes and the added keys, or `None` when nothing is missing.
fn merged(old: &[u8], template: &Template) -> Result<Option<(Vec<u8>, Vec<String>)>> {
    let before = units(old)?;
    let missing = missing(template, &before);
    if missing.is_empty() {
        return Ok(None);
    }
    let mut inserts: Vec<(usize, String)> = Vec::new();
    let mut appended = String::new();
    for section in &template.sections {
        let mut block = String::new();
        for item in missing.iter().filter(|item| &item.section == section) {
            render(item, &mut block);
        }
        if block.is_empty() {
            continue;
        }
        match section_end(&before, section) {
            Some(offset) => inserts.push((offset, block)),
            None => {
                if !(old.is_empty() && appended.is_empty()) {
                    appended.push('\n');
                }
                appended.push_str(section);
                appended.push('\n');
                appended.push_str(&block);
            }
        }
    }
    inserts.push((old.len(), appended));
    // Stable: blocks at one offset keep template order; new sections last.
    inserts.sort_by_key(|(offset, _)| *offset);

    let mut new = Vec::with_capacity(old.len() + 4096);
    let mut inserted: Vec<Range<usize>> = Vec::new();
    let mut cursor = 0;
    for (offset, mut text) in inserts {
        if text.is_empty() {
            continue;
        }
        new.extend_from_slice(&old[cursor..offset]);
        if offset == old.len() && !old.is_empty() && !old.ends_with(b"\n") {
            text.insert(0, '\n');
        }
        inserted.push(new.len()..new.len() + text.len());
        new.extend_from_slice(text.as_bytes());
        cursor = offset;
    }
    new.extend_from_slice(&old[cursor..]);

    // Proof that no existing byte changed: without the insertions, the new
    // file is the old file.
    let mut rest = Vec::with_capacity(old.len());
    let mut cursor = 0;
    for range in &inserted {
        rest.extend_from_slice(&new[cursor..range.start]);
        cursor = range.end;
    }
    rest.extend_from_slice(&new[cursor..]);
    ensure!(
        rest == old,
        "merge would change an existing line; nothing written"
    );
    let after = units(&new)?;
    ensure!(
        assignments(&after) == assignments(&before) && missing_names(template, &after).is_empty(),
        "merge would change a setting; nothing written"
    );
    let added = missing
        .iter()
        .map(|item| item.entry.name().to_string())
        .collect();
    Ok(Some((new, added)))
}

fn merge(layout: &Layout, template: &Template) -> Result<String> {
    let original = read(&layout.core_env, layout.owner)?;
    let Some((new, added)) = merged(&original.bytes, template)? else {
        return Ok("core.env: up to date".to_string());
    };
    commit(layout, &original, &new)?;
    Ok(format!(
        "core.env: added {} settings (commented, off): {}",
        added.len(),
        added.join(", ")
    ))
}

/// Template order: each key's `#:` lines, then the owner's comments and lines
/// for it, else the template default. Retired keys still present go to their
/// section, unknown keys to Other, loose owner comments to Owner notes.
fn tidied(old: &[u8], template: &Template) -> Result<Vec<u8>> {
    let before = units(old)?;
    let mut by_key: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut unknown: Vec<&str> = Vec::new();
    let mut notes: Vec<&str> = Vec::new();
    let mut pending: Vec<&str> = Vec::new();
    for unit in &before {
        match &unit.kind {
            Kind::Comment => pending.push(&unit.text),
            Kind::Assignment(key) | Kind::CommentedKey(key) => {
                let lines = by_key.entry(key).or_insert_with(|| {
                    if template.get(key).is_none() {
                        unknown.push(key);
                    }
                    Vec::new()
                });
                lines.append(&mut pending);
                lines.push(&unit.text);
            }
            Kind::Blank | Kind::Jarvis => notes.append(&mut pending),
        }
    }
    notes.append(&mut pending);

    let mut defaults: Vec<String> = Vec::new();
    let mut out = String::new();
    push_lines(&mut out, template.preamble.iter().map(String::as_str));
    let section = |out: &mut String, header: &str, block: &str| {
        if block.is_empty() {
            return;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(header);
        out.push('\n');
        out.push_str(block);
    };
    for header in &template.sections {
        let mut block = String::new();
        for item in template.items.iter().filter(|item| &item.section == header) {
            let owned = by_key.get(item.entry.name());
            match (&item.entry, owned) {
                (Entry::Retired { .. }, None) => {}
                (Entry::Key { .. }, Some(lines)) => {
                    push_lines(&mut block, item.notes.iter().map(String::as_str));
                    push_lines(&mut block, lines.iter().copied());
                }
                (entry, owned) => {
                    if owned.is_none() && matches!(entry, Entry::Key { .. }) {
                        defaults.push(item.line.clone());
                    }
                    render(item, &mut block);
                    push_lines(&mut block, owned.into_iter().flatten().copied());
                }
            }
        }
        section(&mut out, header, &block);
    }
    let mut other = String::new();
    for key in &unknown {
        push_lines(&mut other, by_key[key].iter().copied());
    }
    section(&mut out, OTHER, &other);
    let mut loose = String::new();
    push_lines(&mut loose, notes);
    section(&mut out, OWNER_NOTES, &loose);

    let after = units(out.as_bytes())?;
    // The owner's lines plus the template defaults added for absent keys.
    let owned = |units: &[Unit], extra: Vec<String>| {
        let mut lines: Vec<String> = units
            .iter()
            .filter(|unit| !matches!(unit.kind, Kind::Blank | Kind::Jarvis))
            .map(|unit| unit.text.clone())
            .chain(extra)
            .collect();
        lines.sort();
        lines
    };
    ensure!(
        owned(&before, defaults) == owned(&after, Vec::new()),
        "tidy would change an owner line; nothing written"
    );
    Ok(out.into_bytes())
}

/// Every `#:` line this template writes.
fn template_lines(template: &Template) -> HashSet<&str> {
    template
        .preamble
        .iter()
        .chain(&template.sections)
        .chain(
            template
                .items
                .iter()
                .flat_map(|item| item.notes.iter().chain([&item.line])),
        )
        .map(String::as_str)
        .chain([OTHER, OWNER_NOTES])
        .collect()
}

/// Each unit's text with what it shows: values become `****`, comments and
/// `#:` lines the template does not write are masked whole, since a comment
/// can hold an old value.
fn masked<'a>(units: &'a [Unit], ours: &HashSet<&str>) -> Vec<(&'a str, String)> {
    units
        .iter()
        .map(|unit| {
            let shown = match &unit.kind {
                Kind::Blank => String::new(),
                Kind::Assignment(_) | Kind::CommentedKey(_) => {
                    let key = unit.text.split_once('=').map_or("", |(key, _)| key);
                    format!("{key}=****")
                }
                Kind::Jarvis if ours.contains(unit.text.as_str()) => unit.text.clone(),
                Kind::Jarvis => format!("{JARVIS_PREFIX} ****"),
                Kind::Comment => format!("{} ****", &unit.text[..1]),
            };
            (unit.text.as_str(), shown)
        })
        .collect()
}

/// A unified diff with three lines of context: compares the real text,
/// prints only the masked text.
fn diff(old: &[(&str, String)], new: &[(&str, String)]) -> String {
    let (n, m) = (old.len(), new.len());
    let mut ops: Vec<(char, &str)> = Vec::with_capacity(n + m);
    // ponytail: quadratic LCS, capped; above the cap the diff is old then new.
    if n.saturating_mul(m) <= 4_000_000 {
        let at = |i: usize, j: usize| i * (m + 1) + j;
        let mut lcs = vec![0u32; (n + 1) * (m + 1)];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[at(i, j)] = if old[i].0 == new[j].0 {
                    lcs[at(i + 1, j + 1)] + 1
                } else {
                    lcs[at(i + 1, j)].max(lcs[at(i, j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && old[i].0 == new[j].0 {
                ops.push((' ', &old[i].1));
                i += 1;
                j += 1;
            } else if i < n && (j == m || lcs[at(i + 1, j)] >= lcs[at(i, j + 1)]) {
                ops.push(('-', &old[i].1));
                i += 1;
            } else {
                ops.push(('+', &new[j].1));
                j += 1;
            }
        }
    } else {
        ops.extend(old.iter().map(|(_, shown)| ('-', shown.as_str())));
        ops.extend(new.iter().map(|(_, shown)| ('+', shown.as_str())));
    }
    let mut shown = vec![false; ops.len()];
    for (index, (op, _)) in ops.iter().enumerate() {
        if *op != ' ' {
            let range = index.saturating_sub(3)..(index + 4).min(ops.len());
            shown[range].iter_mut().for_each(|show| *show = true);
        }
    }
    let mut out =
        String::from("--- core.env (now, values masked)\n+++ core.env (tidied, values masked)\n");
    let mut previous = None;
    for (index, (op, line)) in ops.iter().enumerate().filter(|(index, _)| shown[*index]) {
        if previous.is_none_or(|previous| previous + 1 != index) {
            out.push_str("@@\n");
        }
        out.push(*op);
        out.push_str(line);
        out.push('\n');
        previous = Some(index);
    }
    out
}

fn tidy(
    layout: &Layout,
    template: &Template,
    confirm: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
    let original = read(&layout.core_env, layout.owner)?;
    let new = tidied(&original.bytes, template)?;
    if new == original.bytes {
        return Ok("core.env: already tidy".to_string());
    }
    let (before, after) = (units(&original.bytes)?, units(&new)?);
    let ours = template_lines(template);
    confirm(&diff(&masked(&before, &ours), &masked(&after, &ours)))?;
    let backup = commit(layout, &original, &new)?;
    Ok(format!(
        "core.env: tidied; the previous version is {}",
        backup.display()
    ))
}

/// Read-only report: key names and reasons, never values. `false` when a
/// setting is missing or the file is refused.
fn check(layout: &Layout, template: &Template) -> (String, bool) {
    let result = read(&layout.core_env, layout.owner).and_then(|env| {
        let tidy = tidied(&env.bytes, template)? == env.bytes;
        Ok((units(&env.bytes)?, tidy))
    });
    let (units, tidy) = match result {
        Ok(found) => found,
        Err(error) => return (format!("core.env: refused: {error:#}\n"), false),
    };
    let list = |names: &[&str]| {
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    };
    let missing = missing_names(template, &units);
    let missing: Vec<&str> = missing.iter().map(String::as_str).collect();
    let set: Vec<&str> = units
        .iter()
        .filter_map(|unit| match &unit.kind {
            Kind::Assignment(key) => Some(key.as_str()),
            _ => None,
        })
        .collect();
    let retired: Vec<&str> = set
        .iter()
        .copied()
        .filter(|key| {
            template
                .get(key)
                .is_some_and(|item| matches!(item.entry, Entry::Retired { .. }))
        })
        .collect();
    let unknown: Vec<&str> = set
        .iter()
        .copied()
        .filter(|key| template.get(key).is_none())
        .collect();
    let report = format!(
        "missing settings: {}\nretired keys still set: {}\nkeys Core does not read: {}\nlayout: {}\n",
        list(&missing),
        list(&retired),
        list(&unknown),
        if tidy {
            "tidy"
        } else {
            "not in template order (run: sudo jarvis env tidy)"
        }
    );
    (report, missing.is_empty())
}

/// Backup, then re-read: if core.env changed since it was read (the owner
/// was editing), the backup is removed and nothing is written. Returns the
/// backup path.
fn commit(layout: &Layout, original: &CoreEnv, new: &[u8]) -> Result<PathBuf> {
    ensure!(
        new.len() as u64 <= MAX_BYTES,
        "core.env would grow past 64 KiB; nothing written"
    );
    let directory = layout
        .core_env
        .parent()
        .context("core.env has no directory")?;
    let metadata = fs::symlink_metadata(directory)?;
    ensure!(
        metadata.is_dir() && metadata.uid() == layout.owner && metadata.mode() & 0o022 == 0,
        "the directory of core.env is writable by others; nothing written"
    );
    let backup = backup(layout, directory, &original.bytes)?;
    let current = read(&layout.core_env, layout.owner);
    if !current
        .as_ref()
        .is_ok_and(|current| current.bytes == original.bytes)
    {
        let _ = fs::remove_file(&backup);
    }
    let current = current?;
    ensure!(
        current.bytes == original.bytes,
        "core.env changed while it was being updated; nothing written"
    );
    // ponytail: the re-read-to-rename window is tiny and only the admin
    // config lock is shared; jarvis-credentials.sh run directly takes none.
    // Add a shared flock if that ever matters.
    write_atomic(
        &layout.core_env,
        new,
        0o640,
        Some((layout.owner, current.gid)),
    )?;
    // The write is done; a failed cleanup must not read as a failed write.
    if let Err(error) = prune(directory, &backup) {
        eprintln!("jarvis: warning: {error:#}");
    }
    Ok(backup)
}

/// `core.env.bak-<UTC timestamp>` beside core.env, owner-only.
fn backup(layout: &Layout, directory: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let path = directory.join(format!("{BACKUP_PREFIX}{}", utc_stamp(SystemTime::now())));
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("create backup {}", path.display()))?;
    fchown(&file, Some(layout.owner), Some(layout.backup_group))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    File::open(directory)?.sync_all()?;
    Ok(path)
}

/// Keeps `newest` and the backups before it, KEEP_BACKUPS in all. Names
/// that sort after it (a clock that was ahead) are left alone, so the one
/// just written is never removed.
fn prune(directory: &Path, newest: &Path) -> Result<()> {
    let newest = newest
        .file_name()
        .and_then(|name| name.to_str())
        .context("backup has no name")?;
    let mut older: Vec<String> = fs::read_dir(directory)?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| is_backup(name) && name.as_str() < newest)
        .filter(|name| fs::symlink_metadata(directory.join(name)).is_ok_and(|meta| meta.is_file()))
        .collect();
    older.sort();
    for name in older.iter().rev().skip(KEEP_BACKUPS - 1) {
        fs::remove_file(directory.join(name))
            .with_context(|| format!("remove old backup {name}"))?;
    }
    Ok(())
}

fn is_backup(name: &str) -> bool {
    name.strip_prefix(BACKUP_PREFIX).is_some_and(|stamp| {
        stamp.len() == 16
            && stamp.bytes().enumerate().all(|(index, byte)| match index {
                8 => byte == b'T',
                15 => byte == b'Z',
                _ => byte.is_ascii_digit(),
            })
    })
}

/// `yyyymmddThhmmssZ`, using civil-from-days so no date crate is needed.
fn utc_stamp(time: SystemTime) -> String {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let (days, rest) = ((seconds / 86_400) as i64, seconds % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::symlink, time::Duration};

    const TEMPLATE: &str = "#: intro
#: ── Core ──
#: Why A.
# JARVIS_A=1
# JARVIS_B=
#: ── Features ──
# JARVIS_X_ENABLED=false
#: ── Secrets ──
#: secret JARVIS_PASSWORD -> /etc/jarvis/secrets/p.env
#: ── No longer used ──
#: retired JARVIS_OLD
";

    fn template() -> Template {
        env_template::parse(TEMPLATE).unwrap()
    }

    fn fixture(contents: &str) -> (tempfile::TempDir, Layout) {
        let directory = tempfile::tempdir().unwrap();
        // Like /etc/jarvis: only the owner may write.
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o750)).unwrap();
        let layout = Layout {
            core_env: directory.path().join("core.env"),
            // SAFETY: geteuid and getegid have no preconditions.
            owner: unsafe { libc::geteuid() },
            backup_group: unsafe { libc::getegid() },
        };
        write_env(&layout, contents);
        (directory, layout)
    }

    fn write_env(layout: &Layout, contents: &str) {
        fs::write(&layout.core_env, contents).unwrap();
        fs::set_permissions(&layout.core_env, fs::Permissions::from_mode(0o640)).unwrap();
    }

    fn env(layout: &Layout) -> String {
        fs::read_to_string(&layout.core_env).unwrap()
    }

    fn backups(layout: &Layout) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(layout.core_env.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with(BACKUP_PREFIX))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn merge_adds_under_existing_headers_then_new_sections_and_is_idempotent() {
        let old = "# owner note\nJARVIS_A=5\n#: ── Core ──\nJARVIS_C=\"two\nlines\"\n\n";
        let (_directory, layout) = fixture(old);
        assert_eq!(
            merge(&layout, &template()).unwrap(),
            "core.env: added 3 settings (commented, off): JARVIS_B, JARVIS_X_ENABLED, JARVIS_PASSWORD"
        );
        assert_eq!(
            env(&layout),
            format!(
                "{}# JARVIS_B=\n\n\n#: ── Features ──\n# JARVIS_X_ENABLED=false\n\n#: ── Secrets ──\n{}\n",
                old.trim_end_matches('\n').to_string() + "\n",
                template().get("JARVIS_PASSWORD").unwrap().line
            )
        );
        let backup = layout.core_env.with_file_name(&backups(&layout)[0]);
        assert_eq!(fs::read_to_string(&backup).unwrap(), old);
        assert_eq!(fs::metadata(&backup).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(&layout.core_env).unwrap().mode() & 0o777,
            0o640
        );

        let merged_once = env(&layout);
        assert_eq!(merge(&layout, &template()).unwrap(), "core.env: up to date");
        assert_eq!(env(&layout), merged_once);
        assert_eq!(backups(&layout).len(), 1, "no write, no new backup");
    }

    #[test]
    fn commented_keys_and_pointers_count_as_present() {
        let old = "#JARVIS_A=2\n# JARVIS_B=x\nJARVIS_X_ENABLED=true\n# JARVIS_X_ENABLED=false\n\
                   #: secret JARVIS_PASSWORD -> elsewhere\n";
        assert!(merged(old.as_bytes(), &template()).unwrap().is_none());
        // No trailing newline: the insertion starts on a new line.
        let (new, added) = merged(b"JARVIS_A=1", &template()).unwrap().unwrap();
        assert!(String::from_utf8(new)
            .unwrap()
            .starts_with("JARVIS_A=1\n\n#: ── Core ──\n"));
        assert_eq!(added, ["JARVIS_B", "JARVIS_X_ENABLED", "JARVIS_PASSWORD"]);
    }

    #[test]
    fn secrets_are_only_ever_added_as_pointers() {
        let (new, _) = merged(b"", &template()).unwrap().unwrap();
        let new = String::from_utf8(new).unwrap();
        assert!(new.starts_with("#: ── Core ──\n"));
        assert!(new.contains("#: secret JARVIS_PASSWORD -> "));
        assert!(!new.lines().any(|line| line
            .trim_start_matches(['#', ' '])
            .starts_with("JARVIS_PASSWORD=")));
    }

    #[test]
    fn refuses_unsafe_files_without_naming_values() {
        for bad in [
            "JARVIS_A=s3cr3t\r\n",
            "export JARVIS_A=s3cr3t\n",
            " JARVIS_A=s3cr3t\n",
            "s3cr3t\n",
            "JARVIS_A=\"s3cr3t\n",
            "JARVIS_A=s3cr3t\nJARVIS_A=s3cr3t2\n",
            // systemd keeps reading after a closing quote.
            "JARVIS_A=\"s3cr3t\"\\\n",
            "JARVIS_A=\"s3cr3t\"'\n'\n",
            "JARVIS_A=\"s3cr3t\" more\n",
            // bash, which sources the file, would split these differently.
            "JARVIS_A=it's s3cr3t\n",
            "JARVIS_A=s3cr3t\\\nit's\n",
            "JARVIS_A=\"$(s3cr3t)\"\n",
            "JARVIS_A=`s3cr3t`\n",
            // systemd before v254 continues a comment ending in a backslash.
            "# s3cr3t \\\nJARVIS_A=s3cr3t\n",
            "; s3cr3t \\\\\\\nJARVIS_A=s3cr3t\n",
            "#: s3cr3t \\\n",
        ] {
            let (_directory, layout) = fixture(bad);
            let error = format!("{:#}", merge(&layout, &template()).unwrap_err());
            assert!(!error.contains("s3cr3t"), "{error}");
            assert_eq!(env(&layout), bad);
            assert!(backups(&layout).is_empty());
            let (report, complete) = check(&layout, &template());
            assert!(!complete && report.starts_with("core.env: refused"));
            assert!(!report.contains("s3cr3t"), "{report}");
            let error = tidy(&layout, &template(), |_| Ok(())).unwrap_err();
            assert!(!format!("{error:#}").contains("s3cr3t"));
        }

        let (directory, layout) = fixture("JARVIS_A=1\n");
        fs::set_permissions(&layout.core_env, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(merge(&layout, &template()).is_err());
        write_env(&layout, &"#".repeat(64 * 1024 + 1));
        assert!(merge(&layout, &template()).is_err());
        let real = directory.path().join("real.env");
        fs::rename(&layout.core_env, &real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&real, &layout.core_env).unwrap();
        assert!(merge(&layout, &template()).is_err());
        assert!(backups(&layout).is_empty());

        assert!(units(b"JARVIS_A=\"a b\" \t\nJARVIS_B='x\ny'\n").is_ok());
        assert!(units(b"# an even run \\\\\nJARVIS_A=1\n").is_ok());
    }

    #[test]
    fn refuses_a_result_over_64_kib_and_an_open_directory() {
        let big = format!("JARVIS_A=1\n# {}\n", "n".repeat(64 * 1024 - 20));
        let (directory, layout) = fixture(&big);
        let error = merge(&layout, &template()).unwrap_err();
        assert!(format!("{error:#}").contains("64 KiB"));
        assert_eq!(env(&layout), big);

        write_env(&layout, "JARVIS_A=1\n");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o772)).unwrap();
        let error = merge(&layout, &template()).unwrap_err();
        assert!(format!("{error:#}").contains("writable by others"));
        assert!(backups(&layout).is_empty());
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn refuses_a_template_others_can_write() {
        let (directory, layout) = fixture("");
        let path = directory.path().join("core.env.template");
        fs::write(&path, TEMPLATE).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_template(&path, layout.owner).is_ok());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(load_template(&path, layout.owner).is_err());
        assert!(load_template(&path, layout.owner + 1).is_err());
    }

    #[test]
    fn a_concurrent_edit_aborts_the_write() {
        let (_directory, layout) = fixture("JARVIS_A=1\n");
        let original = read(&layout.core_env, layout.owner).unwrap();
        write_env(&layout, "JARVIS_A=2\n");
        let error = commit(&layout, &original, b"JARVIS_A=3\n").unwrap_err();
        assert!(format!("{error:#}").contains("nothing written"));
        assert_eq!(env(&layout), "JARVIS_A=2\n");
        assert!(backups(&layout).is_empty(), "the unused backup is removed");
    }

    #[test]
    fn keeps_only_the_newest_five_backups() {
        let (_directory, layout) = fixture("JARVIS_A=1\n");
        let directory = layout.core_env.parent().unwrap();
        for day in 1..=6 {
            fs::write(
                directory.join(format!("core.env.bak-2000010{day}T000000Z")),
                "",
            )
            .unwrap();
        }
        fs::write(directory.join("core.env.bak-notes"), "").unwrap();
        merge(&layout, &template()).unwrap();
        let kept = backups(&layout);
        assert_eq!(kept.len(), 6, "{kept:?}");
        assert!(kept.contains(&"core.env.bak-notes".to_string()));
        assert!(!kept.contains(&"core.env.bak-20000102T000000Z".to_string()));
        assert!(kept.contains(&"core.env.bak-20000103T000000Z".to_string()));
    }

    #[test]
    fn a_clock_that_was_ahead_never_prunes_the_new_backup() {
        let (_directory, layout) = fixture("JARVIS_A=1\n");
        let directory = layout.core_env.parent().unwrap();
        for day in 1..=6 {
            fs::write(
                directory.join(format!("core.env.bak-2999010{day}T000000Z")),
                "",
            )
            .unwrap();
        }
        merge(&layout, &template()).unwrap();
        let kept = backups(&layout);
        assert_eq!(kept.len(), 7, "{kept:?}");
        assert!(kept
            .iter()
            .any(|name| !name.starts_with("core.env.bak-2999")));
    }

    const UNTIDY: &str = "RUST_LOG=s3cr3t1\n# about a\nJARVIS_A=s3cr3t2\n# JARVIS_A=1\n\n\
                          # loose note\n\nJARVIS_OLD=s3cr3t3\nJARVIS_PASSWORD=\"s3cr3t4\nline\"\n";

    #[test]
    fn tidy_sorts_by_template_and_keeps_every_owner_line() {
        let pointer = template().get("JARVIS_PASSWORD").unwrap().line.clone();
        let expected = format!(
            "#: intro\n\n#: ── Core ──\n#: Why A.\n# about a\nJARVIS_A=s3cr3t2\n# JARVIS_A=1\n# JARVIS_B=\n\n\
             #: ── Features ──\n# JARVIS_X_ENABLED=false\n\n\
             #: ── Secrets ──\n{pointer}\nJARVIS_PASSWORD=\"s3cr3t4\nline\"\n\n\
             #: ── No longer used ──\n#: retired JARVIS_OLD\nJARVIS_OLD=s3cr3t3\n\n\
             #: ── Other (not read by Core) ──\nRUST_LOG=s3cr3t1\n\n\
             #: ── Owner notes ──\n# loose note\n"
        );
        let new = tidied(UNTIDY.as_bytes(), &template()).unwrap();
        assert_eq!(String::from_utf8(new.clone()).unwrap(), expected);
        assert_eq!(tidied(&new, &template()).unwrap(), new, "idempotent");
        assert!(merged(&new, &template()).unwrap().is_none());
    }

    #[test]
    fn tidy_shows_a_masked_diff_and_writes_only_after_confirmation() {
        let (_directory, layout) = fixture(UNTIDY);
        let error = tidy(&layout, &template(), |_| bail!("unchanged")).unwrap_err();
        assert_eq!(error.to_string(), "unchanged");
        assert_eq!(env(&layout), UNTIDY);
        assert!(backups(&layout).is_empty());

        let mut shown = String::new();
        tidy(&layout, &template(), |diff| {
            shown = diff.to_string();
            Ok(())
        })
        .unwrap();
        assert!(!shown.contains("s3cr3t"), "{shown}");
        assert!(shown.contains("JARVIS_A=****") && shown.contains("+# JARVIS_B=****"));
        assert!(shown.contains("+#: ── Core ──") && shown.contains("# ****"));
        assert!(!shown.contains("loose note") && !shown.contains("about a"));
        assert_eq!(
            env(&layout).as_bytes(),
            tidied(UNTIDY.as_bytes(), &template()).unwrap()
        );
        assert_eq!(backups(&layout).len(), 1);
        assert_eq!(
            tidy(&layout, &template(), |_| bail!("not asked")).unwrap(),
            "core.env: already tidy"
        );
    }

    #[test]
    fn the_diff_masks_comments_and_foreign_jarvis_lines() {
        let text = "#: ── Core ──\n#:JARVIS_A=s3cr3t1\n# export JARVIS_A=s3cr3t2\n\
                    #JARVIS_B = s3cr3t3\n; pw s3cr3t4\n# JARVIS_B=s3cr3t5\n";
        let units = units(text.as_bytes()).unwrap();
        let template = template();
        let shown: Vec<String> = masked(&units, &template_lines(&template))
            .into_iter()
            .map(|(_, shown)| shown)
            .collect();
        assert_eq!(
            shown,
            [
                "#: ── Core ──",
                "#: ****",
                "# ****",
                "# ****",
                "; ****",
                "# JARVIS_B=****"
            ]
        );
    }

    #[test]
    fn check_reports_names_only() {
        let (_directory, layout) = fixture(UNTIDY);
        let (report, complete) = check(&layout, &template());
        assert!(!complete);
        assert_eq!(
            report,
            "missing settings: JARVIS_B, JARVIS_X_ENABLED\nretired keys still set: JARVIS_OLD\n\
             keys Core does not read: RUST_LOG\nlayout: not in template order (run: sudo jarvis env tidy)\n"
        );
        merge(&layout, &template()).unwrap();
        assert!(check(&layout, &template()).1);
    }

    #[test]
    fn the_release_template_merges_into_an_installer_file() {
        let template =
            env_template::parse(include_str!("../../../deploy/systemd/core.env.template")).unwrap();
        let old = "JARVIS_ENVIRONMENT=production\nJARVIS_SURREAL_PASSWORD=fixture\n\
                   JARVIS_AGENT_ENABLED=false\nJARVIS_LLM_PROVIDER=router\n";
        let (new, added) = merged(old.as_bytes(), &template).unwrap().unwrap();
        let text = String::from_utf8(new.clone()).unwrap();
        assert!(text.starts_with(old));
        assert!(added.contains(&"JARVIS_MEMORY_ENABLED".to_string()));
        assert!(!added.contains(&"JARVIS_SURREAL_PASSWORD".to_string()));
        assert!(text
            .lines()
            .all(|line| line.starts_with('#') || line.is_empty() || old.contains(line)));
        assert!(!text
            .lines()
            .any(|line| line.starts_with("# ") && line.contains("API_KEY=")));
        assert!(merged(&new, &template).unwrap().is_none());
        let tidy = tidied(&new, &template).unwrap();
        assert_eq!(tidied(&tidy, &template).unwrap(), tidy);
        assert!(merged(&tidy, &template).unwrap().is_none());
    }

    #[test]
    fn utc_stamps_are_calendar_correct() {
        let at = |seconds| utc_stamp(UNIX_EPOCH + Duration::from_secs(seconds));
        assert_eq!(at(0), "19700101T000000Z");
        assert_eq!(at(951_782_400), "20000229T000000Z");
        assert_eq!(at(1_796_475_845), "20261205T130405Z");
        assert!(is_backup(&format!("{BACKUP_PREFIX}{}", at(1_796_475_845))));
        assert!(!is_backup("core.env.bak-2026120T130405Z"));
    }
}
