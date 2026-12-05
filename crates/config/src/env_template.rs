//! Grammar of `deploy/systemd/core.env.template`, shared by the CI drift test
//! and `jarvis env merge` / `jarvis env tidy`.
//!
//! - `#: ── Name ──` starts a section.
//! - `#: text` explains the entry directly below it.
//! - `# JARVIS_KEY=<code default>` is a key with its default. Every key line
//!   is commented: the template has no active lines.
//! - `#: secret JARVIS_KEY -> /etc/jarvis/secrets/<file>.env` points to a
//!   secret; the template never holds the key itself.
//! - `#: retired JARVIS_KEY` marks a key no code reads any more.
//!
//! `#:` lines belong to Jarvis; every other line in a core.env belongs to the
//! owner. Errors name line numbers only, never values.

/// Prefix of every Jarvis-owned line.
pub const JARVIS_PREFIX: &str = "#:";
/// Prefix of a section header line.
pub const SECTION_PREFIX: &str = "#: ── ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Key { name: String, default: String },
    Secret { name: String, file: String },
    Retired { name: String },
}

impl Entry {
    pub fn name(&self) -> &str {
        match self {
            Entry::Key { name, .. } | Entry::Secret { name, .. } | Entry::Retired { name } => name,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    /// The section header line this entry belongs to, as written.
    pub section: String,
    /// `#:` explanation lines directly above the entry, as written.
    pub notes: Vec<String>,
    /// The entry line as written.
    pub line: String,
    pub entry: Entry,
}

#[derive(Debug, Clone, Default)]
pub struct Template {
    /// `#:` lines before the first section.
    pub preamble: Vec<String>,
    /// Section header lines in template order.
    pub sections: Vec<String>,
    /// Entries in template order.
    pub items: Vec<Item>,
}

impl Template {
    pub fn get(&self, name: &str) -> Option<&Item> {
        self.items.iter().find(|item| item.entry.name() == name)
    }
}

/// `JARVIS_` followed by upper-case letters, digits and underscores.
pub fn is_jarvis_key(name: &str) -> bool {
    name.strip_prefix("JARVIS_").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

pub fn parse(text: &str) -> Result<Template, String> {
    let mut template = Template::default();
    let mut notes: Vec<String> = Vec::new();
    let mut names = std::collections::HashSet::new();
    if let Some(index) = text.find('\r') {
        let number = text[..index].matches('\n').count() + 1;
        return Err(format!("template line {number}: carriage return"));
    }
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let fail = |what: &str| Err(format!("template line {number}: {what}"));
        if (line.len() - line.trim_end_matches('\\').len()) % 2 == 1 {
            // systemd before v254 continues such a comment onto the next line.
            return fail("an odd number of trailing backslashes continues the line");
        }
        if line.is_empty() {
            if !notes.is_empty() && !template.sections.is_empty() {
                return fail("explanation is not directly above an entry");
            }
            template.preamble.append(&mut notes);
            continue;
        }
        if line.starts_with(SECTION_PREFIX) {
            if !notes.is_empty() && !template.sections.is_empty() {
                return fail("explanation is not directly above an entry");
            }
            template.preamble.append(&mut notes);
            if template.sections.iter().any(|section| section == line) {
                return fail("duplicate section");
            }
            template.sections.push(line.to_string());
            continue;
        }
        let entry = if let Some(rest) = line.strip_prefix("#: secret ") {
            let Some((name, file)) = rest.split_once(" -> ") else {
                return fail("malformed secret pointer");
            };
            if !(file.starts_with("/etc/jarvis/secrets/") && file.ends_with(".env")) {
                return fail("secret pointer must name /etc/jarvis/secrets/<file>.env");
            }
            Entry::Secret {
                name: name.to_string(),
                file: file.to_string(),
            }
        } else if let Some(name) = line.strip_prefix("#: retired ") {
            Entry::Retired {
                name: name.to_string(),
            }
        } else if line == JARVIS_PREFIX || line.starts_with("#: ") {
            notes.push(line.to_string());
            continue;
        } else if let Some(rest) = line.strip_prefix("# ") {
            let Some((name, default)) = rest.split_once('=') else {
                return fail("expected `# JARVIS_KEY=default`");
            };
            if default.contains(" #") || default.contains('"') || default.contains('\'') {
                return fail("a default must not hold a comment or quotes");
            }
            Entry::Key {
                name: name.to_string(),
                default: default.to_string(),
            }
        } else {
            return fail("expected a `#:` line or a commented `# JARVIS_KEY=` line");
        };
        if !is_jarvis_key(entry.name()) {
            return fail("malformed key name");
        }
        let Some(section) = template.sections.last() else {
            return fail("entry before the first section");
        };
        if !names.insert(entry.name().to_string()) {
            return fail("duplicate key");
        }
        template.items.push(Item {
            section: section.clone(),
            notes: std::mem::take(&mut notes),
            line: line.to_string(),
            entry,
        });
    }
    if !notes.is_empty() {
        return Err("template ends with an explanation and no entry".to_string());
    }
    Ok(template)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sections_notes_and_entries() {
        let text = "#: intro\n\n#: ── A ──\n#: why\n# JARVIS_X=1\n\n#: ── B ──\n#: secret JARVIS_P -> /etc/jarvis/secrets/p.env\n#: retired JARVIS_OLD\n";
        let template = parse(text).unwrap();
        assert_eq!(template.preamble, ["#: intro"]);
        assert_eq!(template.sections, ["#: ── A ──", "#: ── B ──"]);
        assert_eq!(template.items[0].notes, ["#: why"]);
        assert_eq!(
            template.items[0].entry,
            Entry::Key {
                name: "JARVIS_X".into(),
                default: "1".into()
            }
        );
        assert_eq!(template.items[1].section, "#: ── B ──");
        assert!(matches!(template.items[2].entry, Entry::Retired { .. }));
        assert!(parse("#: ── A ──\n#: a path \\\\\n# JARVIS_X=1\n").is_ok());
    }

    #[test]
    fn refuses_what_the_grammar_does_not_allow() {
        for bad in [
            "#: ── A ──\nJARVIS_X=1\n",
            "#: ── A ──\n# JARVIS_X=1 # note\n",
            "#: ── A ──\n# JARVIS_X=\"1\"\n",
            "#: ── A ──\n# JARVIS_X=1\n# JARVIS_X=2\n",
            "#: ── A ──\n# RUST_LOG=info\n",
            "# JARVIS_X=1\n",
            "#: ── A ──\n#: dangling\n\n# JARVIS_X=1\n",
            "#: ── A ──\n#: secret JARVIS_P -> /etc/jarvis/core.env\n",
            "#: ── A ──\n# JARVIS_X=1\r\n",
            "#: ── A ──\n# plain owner comment\n",
            "#: ── A ──\n#: why \\\n# JARVIS_X=1\n",
            "#: ── A ──\n# JARVIS_X=a\\\\\\\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
