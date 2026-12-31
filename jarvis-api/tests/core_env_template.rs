//! Drift guard for `deploy/systemd/core.env.template`: every setting Core
//! reads is listed, nothing stale is listed, and every feature is off.

use std::{collections::BTreeSet, fs, path::Path};

use jarvis_config::{
    env_template::{self, Entry, Template},
    AppConfig,
};

/// `JARVIS_` literals in the source that are not Core settings, with why.
const NOT_CORE: &[(&str, &str)] = &[
    ("JARVIS_CODEX_EXECUTION_ENABLED", "Codex broker env file"),
    ("JARVIS_CODEX_OPENSANDBOX_API_KEY", "Codex broker env file"),
    ("JARVIS_CODEX_OPENSANDBOX_ENDPOINT", "Codex broker env file"),
    ("JARVIS_CODEX_WORKLOAD_IMAGE", "Codex broker env file"),
    (
        "JARVIS_CODEX_REVIEWED_VERSION",
        "Codex chat worker env file",
    ),
    ("JARVIS_COPIER_BROKER_CORE_PEER", "copier broker unit"),
    ("JARVIS_COPIER_BROKER_SOCKET", "copier broker unit"),
    ("JARVIS_COPIER_LIVE_ENABLED", "copier broker unit"),
    ("JARVIS_IBKR_BROKER_ALLOWED_PEERS", "IBKR broker env file"),
    ("JARVIS_IBKR_OAUTH_REALM", "IBKR broker env file"),
    ("JARVIS_PAGE_READER_ALLOWED_PEERS", "page reader env file"),
    ("JARVIS_PAGE_READER_SOCKET", "page reader env file"),
    ("JARVIS_PRIVATE_AGENT_REPOSITORY", "private agent updater"),
    (
        "JARVIS_PRIVATE_AGENT_REQUIRE_SIGNED",
        "private agent updater",
    ),
    ("JARVIS_PRIVATE_AGENT_SOURCE", "private agent updater"),
    ("JARVIS_SIGNAL_INGEST_CORE_PEER", "signal ingest unit"),
    ("JARVIS_SIGNAL_INGEST_SOCKET", "signal ingest unit"),
    ("JARVIS_UPDATE_REPOSITORY", "Core updater config"),
    ("JARVIS_UPDATE_CHANNEL", "Core updater config"),
    ("JARVIS_GITHUB_CURL_NETRC", "Core updater child environment"),
    ("JARVIS_POLICY_NAMESPACE_FIXTURE", "root-only test fixture"),
    ("JARVIS_SURREAL_TEST_ENDPOINT", "database test fixture"),
    ("JARVIS_SURREAL_TEST_USER", "database test fixture"),
    ("JARVIS_SURREAL_TEST_PASS", "database test fixture"),
];

/// Secret-looking names that are not secrets, with why.
const NOT_SECRET: &[(&str, &str)] = &[(
    "JARVIS_BOOTSTRAP_SECRET_SHA256",
    "a SHA-256 verifier, not the secret",
)];

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

fn template() -> Template {
    let text = fs::read_to_string(repo().join("deploy/systemd/core.env.template")).unwrap();
    env_template::parse(&text).unwrap()
}

/// Source without its inline `#[cfg(test)] mod … {` module.
fn without_test_module(source: &str) -> &str {
    let mut offset = 0;
    let mut previous_is_cfg_test = false;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim();
        if previous_is_cfg_test && trimmed.starts_with("mod ") && trimmed.ends_with('{') {
            return &source[..offset];
        }
        previous_is_cfg_test = trimmed == "#[cfg(test)]";
        offset += line.len();
    }
    source
}

fn literals(dir: &Path, found: &mut BTreeSet<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" {
                literals(&path, found);
            }
            continue;
        }
        if !name.ends_with(".rs") || name == "tests.rs" || name.ends_with("_tests.rs") {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        // Exact `"JARVIS_[A-Z0-9_]+"` literals.
        let code = without_test_module(&source);
        for (start, _) in code.match_indices("\"JARVIS_") {
            let rest = &code[start + 1..];
            if let Some((candidate, _)) = rest.split_once('"') {
                if env_template::is_jarvis_key(candidate) {
                    found.insert(candidate.to_string());
                }
            }
        }
    }
}

/// Every `JARVIS_` setting Core reads.
fn read_by_core() -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = AppConfig::field_names()
        .iter()
        .map(|field| format!("JARVIS_{}", field.to_ascii_uppercase()))
        .collect();
    literals(&repo().join("jarvis-api/src"), &mut keys);
    for crate_dir in fs::read_dir(repo().join("crates")).unwrap() {
        let src = crate_dir.unwrap().path().join("src");
        if src.is_dir() {
            literals(&src, &mut keys);
        }
    }
    for (key, _) in NOT_CORE {
        keys.remove(*key);
    }
    keys
}

#[test]
fn template_lists_exactly_the_settings_core_reads() {
    let template = template();
    let listed: BTreeSet<String> = template
        .items
        .iter()
        .filter(|item| !matches!(item.entry, Entry::Retired { .. }))
        .map(|item| item.entry.name().to_string())
        .collect();
    let read = read_by_core();
    let missing: Vec<_> = read.difference(&listed).collect();
    assert!(missing.is_empty(), "missing from the template: {missing:?}");
    let stale: Vec<_> = listed.difference(&read).collect();
    assert!(
        stale.is_empty(),
        "listed but not read by Core (mark them retired): {stale:?}"
    );
    for item in &template.items {
        if let Entry::Retired { name } = &item.entry {
            assert!(!read.contains(name), "{name} is retired but still read");
        }
    }
}

#[test]
fn template_lists_every_key_the_installer_writes() {
    let template = template();
    let script = fs::read_to_string(repo().join("deploy/systemd/generate-core-env.sh")).unwrap();
    for line in script.lines() {
        let Some((key, _)) = line.split_once('=') else {
            continue;
        };
        if env_template::is_jarvis_key(key) {
            let item = template.get(key);
            assert!(
                item.is_some_and(|item| !matches!(item.entry, Entry::Retired { .. })),
                "generate-core-env.sh writes {key}, the template lacks it"
            );
        }
    }
}

#[test]
fn every_feature_is_off_by_default() {
    let template = template();
    let features = template
        .sections
        .iter()
        .find(|section| section.starts_with("#: ── Features"))
        .expect("Features section");
    for item in &template.items {
        let Entry::Key { name, default } = &item.entry else {
            continue;
        };
        if &item.section == features {
            let off = if name == "JARVIS_LAYA_MODE" {
                "off"
            } else {
                "false"
            };
            assert_eq!(default, off, "{name} must default to {off}");
        }
        if name.ends_with("_ENABLED") {
            assert_eq!(&item.section, features, "{name} belongs under Features");
        }
    }
}

#[test]
fn every_enabled_switch_defaults_to_false_in_code() {
    // ponytail: a text scan; it does not see a hand-written default function.
    let source = fs::read_to_string(repo().join("crates/config/src/lib.rs")).unwrap();
    let mut attributes: Vec<&str> = Vec::new();
    for line in source.lines().map(str::trim) {
        if line.starts_with("#[") {
            attributes.push(line);
        } else if line.starts_with("pub ") && line.contains("_enabled: bool") {
            assert_eq!(
                attributes,
                ["#[serde(default)]"],
                "{line} needs a plain #[serde(default)] so it is off"
            );
        }
        if !line.starts_with("#[") && !line.starts_with("///") {
            attributes.clear();
        }
    }
}

#[test]
fn secrets_are_pointers_not_settings() {
    for item in template().items {
        let Entry::Key { name, .. } = &item.entry else {
            continue;
        };
        let words: Vec<&str> = name.split('_').collect();
        let secret_like = words
            .iter()
            .any(|word| ["PASSWORD", "TOKEN", "PRIVATE", "SECRET"].contains(word))
            || words.windows(2).any(|pair| pair == ["API", "KEY"]);
        assert!(
            !secret_like || NOT_SECRET.iter().any(|(key, _)| key == name),
            "{name} looks secret: list it as `#: secret {name} -> /etc/jarvis/secrets/<file>.env`"
        );
    }
}
