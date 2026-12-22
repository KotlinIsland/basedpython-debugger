//! the shipped skill, served over MCP's skills extension
//!
//! `skills/bpd/SKILL.md` is one file, and it reaches an agent two ways: off
//! disk, for a client that reads skills from a directory, and from this server,
//! for a host that speaks the `io.modelcontextprotocol/skills` extension. the
//! bytes are the same bytes — [`SKILL_MD`] is the file on disk, compiled in —
//! so there is no second copy that could come to say something else
//!
//! the extension needs MCP's 2026-07-28 revision, whose capabilities are the
//! only ones with an `extensions` field, so `skills/list` and `skills/get` are
//! not methods of an older one. the file is a resource in every revision: a
//! resource is read at the host's discretion and is load bearing in none of
//! them, which is the same rule that already governs the skill
//!
//! nothing here may be the only place something is said, for the reason
//! nothing in a resource may be — see `docs/development/mcp.md`

use sha2::{Digest as _, Sha256};

/// the extension this module implements, as a capability key
pub const EXTENSION: &str = "io.modelcontextprotocol/skills";

/// the skill, exactly as it is on disk
pub const SKILL_MD: &str = include_str!("../../../skills/bpd/SKILL.md");

/// what a SKILL.md is served as
const MIME: &str = "text/markdown";

/// the most characters the agent skills format allows a description
const DESCRIPTION_MAX: usize = 1024;

/// the most characters the agent skills format allows a name
const NAME_MAX: usize = 64;

/// one skill, as the extension describes it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// the frontmatter, field by field, in the order the file has it
    pub frontmatter: Vec<(String, String)>,
    /// the file
    pub text: &'static str,
    /// every tool the file names, so that a renamed one breaks a test
    ///
    /// the same declaration a resource makes, checked the same way by
    /// `crates/bpd_mcp/tests/teaching.rs`: each has to be a tool this server
    /// offers and has to be in the text, and a tool in the text has to be here
    pub mentions: &'static [&'static str],
}

/// every tool `skills/bpd/SKILL.md` names
const BPD_MENTIONS: &[&str] = &[
    "launch",
    "set_breakpoints",
    "continue_",
    "state",
    "stack",
    "variables",
    "evaluate",
    "step_over",
    "step_in",
    "step_out",
    "wait",
    "run_script",
    "recompositions",
    "watch_recompositions",
    "threads",
    "pause",
    "stop_the_world",
    "sessions",
    "terminate",
];

impl Skill {
    /// a field of the frontmatter
    pub fn field(&self, key: &str) -> Option<&str> {
        self.frontmatter
            .iter()
            .find(|(field, _)| field == key)
            .map(|(_, value)| value.as_str())
    }

    /// the skill's name, which is the last segment of its uri
    pub fn name(&self) -> &str {
        self.field("name")
            .expect("a skill is read only once its frontmatter has been seen to name it")
    }

    /// the uri its SKILL.md is read at
    ///
    /// one segment of skill path, which is the authority and the final segment
    /// both. the extension requires the final segment to be the frontmatter's
    /// `name`, so the uri is built from the name rather than written beside it
    pub fn uri(&self) -> String {
        format!("skill://{}/SKILL.md", self.name())
    }

    /// `sha256:` and the hex digest of the file's bytes, as the extension has it
    pub fn digest(&self) -> String {
        let digest = Sha256::digest(self.text.as_bytes());
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            write!(hex, "{byte:02x}").expect("writing to a string cannot fail");
        }
        format!("sha256:{hex}")
    }

    /// how many bytes the file is
    pub const fn size(&self) -> usize {
        self.text.len()
    }

    /// the skill as `skills/list` and `skills/get` carry it
    ///
    /// the manifest is the whole skill: SKILL.md is the only file in the
    /// directory, and the extension requires every file to be listed once
    pub fn entry(&self) -> serde_json::Value {
        let frontmatter: serde_json::Map<String, serde_json::Value> = self
            .frontmatter
            .iter()
            .map(|(key, value)| (key.clone(), value.clone().into()))
            .collect();
        serde_json::json!({
            "uri": self.uri(),
            "frontmatter": frontmatter,
            "resources": [
                { "uri": self.uri(), "digest": self.digest(), "size": self.size() },
            ],
        })
    }

    /// SKILL.md as the object `resources/list` carries
    pub fn listing(&self) -> serde_json::Value {
        serde_json::json!({
            "uri": self.uri(),
            "name": self.name(),
            "description": self.field("description"),
            "mimeType": MIME,
            "size": self.size(),
        })
    }

    /// SKILL.md as the object `resources/read` carries
    pub fn contents(&self) -> serde_json::Value {
        serde_json::json!({ "uri": self.uri(), "mimeType": MIME, "text": self.text })
    }
}

/// every skill this server serves
///
/// # panics
///
/// when the shipped SKILL.md's frontmatter is not one this server can read
/// exactly. serving a manifest whose frontmatter differs from the file's is a
/// verification failure on every host, so a skill that cannot be read
/// exactly is not served at all — and `the_shipped_skill_is_read_exactly`
/// fails before one is built
pub fn skills() -> Vec<Skill> {
    let skill = read(SKILL_MD).unwrap_or_else(|reason| {
        panic!("skills/bpd/SKILL.md is served over MCP and its frontmatter cannot be: {reason}")
    });
    vec![Skill {
        mentions: BPD_MENTIONS,
        ..skill
    }]
}

/// read a SKILL.md, refusing one whose frontmatter this cannot read exactly
///
/// the extension makes a host compare the manifest's frontmatter with the
/// file's, field by field, and refuse the skill on any difference. so this
/// reads the one shape of YAML whose value is the text as written — `key:
/// value` on one line, a plain scalar with nothing YAML would read as syntax —
/// and refuses everything else by line, rather than reading a quoted, folded
/// or nested value approximately and serving a manifest a host would reject
pub fn read(text: &'static str) -> Result<Skill, String> {
    let body = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
        .ok_or("it does not open with a `---` line of frontmatter")?;
    let mut frontmatter: Vec<(String, String)> = Vec::new();
    let mut closed = false;
    for line in body.lines() {
        if line == "---" {
            closed = true;
            break;
        }
        let (key, value) = field(line)?;
        if frontmatter.iter().any(|(seen, _)| seen == key) {
            return Err(format!("it sets `{key}` twice"));
        }
        frontmatter.push((key.to_string(), value.to_string()));
    }
    if !closed {
        return Err("its frontmatter has no closing `---` line".to_string());
    }

    let skill = Skill {
        frontmatter,
        text,
        mentions: &[],
    };
    let name = skill.field("name").ok_or("its frontmatter has no `name`")?;
    named_as_the_format_allows(name)?;
    let description = skill
        .field("description")
        .ok_or("its frontmatter has no `description`")?;
    if description.chars().count() > DESCRIPTION_MAX {
        return Err(format!(
            "its description is {} characters, and the agent skills format allows \
             {DESCRIPTION_MAX}",
            description.chars().count()
        ));
    }
    Ok(skill)
}

/// one `key: value` line whose value is exactly the text after the colon
fn field(line: &str) -> Result<(&str, &str), String> {
    let refused = |why: &str| format!("the frontmatter line `{line}` {why}");
    let (key, value) = line
        .split_once(": ")
        .ok_or_else(|| refused("is not `key: value` on one line"))?;
    let key_shaped = key
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_lowercase())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !key_shaped {
        return Err(refused("does not start with a lowercase key"));
    }
    if value.is_empty() || value != value.trim() {
        return Err(refused("has a value with space around it, or none"));
    }
    // a plain scalar is read as written only when nothing in it is YAML
    // syntax: an indicator at its start, or `: ` and ` #` inside it, change
    // what the value is, and a tab is not whitespace YAML agrees on
    let starts_as_syntax = value.starts_with([
        '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@',
        '`',
    ]);
    let syntax =
        starts_as_syntax || value.contains(": ") || value.contains(" #") || value.contains('\t');
    if syntax || value.ends_with(':') || resolves_as_other_than_a_string(value) {
        return Err(refused(
            "has a value YAML may read as something other than its text — \
             served frontmatter has to equal what a host's YAML parser reads, \
             so a value that is a null, a boolean, a number or a date to one \
             is refused rather than served as a string",
        ));
    }
    Ok((key, value))
}

/// whether a plain scalar is one a YAML parser resolves to something that is
/// not a string
///
/// the union of YAML 1.2's core schema and YAML 1.1's types, because hosts
/// read frontmatter with both — `PyYAML` is 1.1, where `yes`, `on`, `1:20` and a
/// bare date are not strings, and most others are 1.2. a value either reads as
/// its text in every one of them or it is not served
fn resolves_as_other_than_a_string(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let unsigned = lower.trim_start_matches(['+', '-']);
    let digits = unsigned.replace('_', "");
    let word = [
        "null", "~", "true", "false", "yes", "no", "on", "off", "y", "n", "=",
    ]
    .contains(&lower.as_str());
    let special = [".inf", ".nan"].contains(&unsigned);
    // rust's float grammar is a superset of both YAMLs' decimal ints and
    // floats once `_` is gone, so what it parses some YAML may read as a number
    let decimal = digits.parse::<f64>().is_ok();
    let radix = [("0x", 16), ("0o", 8), ("0b", 2)]
        .iter()
        .any(|(prefix, radix)| {
            digits
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_digit(*radix)))
        });
    // YAML 1.1's base 60: `1:20` is 80, and `1:20.5` a float
    let sexagesimal = digits.contains(':')
        && digits
            .split(':')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit() || c == '.'));
    word || special || decimal || radix || sexagesimal || dated(value)
}

/// whether a value is a YAML timestamp: a date, alone or followed by a time
fn dated(value: &str) -> bool {
    let mut parts = value.splitn(3, '-');
    let (Some(year), Some(month), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let day_len = rest.chars().take_while(char::is_ascii_digit).count();
    let digits = |part: &str, lengths: &[usize]| {
        lengths.contains(&part.len()) && part.chars().all(|c| c.is_ascii_digit())
    };
    if !(digits(year, &[4]) && digits(month, &[1, 2]) && [1, 2].contains(&day_len)) {
        return false;
    }
    let after = &rest[day_len..];
    // a date alone, or one a time follows: `T`, `t` or spaces, then a digit
    after.is_empty()
        || after
            .trim_start_matches(['T', 't', ' '])
            .starts_with(|c: char| c.is_ascii_digit())
            && after.len() > after.trim_start_matches(['T', 't', ' ']).len()
}

/// the agent skills format's rule for a name
fn named_as_the_format_allows(name: &str) -> Result<(), String> {
    let allowed = !name.is_empty()
        && name.chars().count() <= NAME_MAX
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--");
    if allowed {
        Ok(())
    } else {
        Err(format!(
            "its name `{name}` is not one the agent skills format allows: \
             lowercase letters, digits and single hyphens, at most {NAME_MAX} \
             characters, neither starting nor ending with a hyphen"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_skill_is_read_exactly() {
        let skill = read(SKILL_MD).expect("the shipped skill's frontmatter is readable");
        assert_eq!(skill.name(), "bpd");
        assert_eq!(skill.uri(), "skill://bpd/SKILL.md");
        assert!(
            skill
                .uri()
                .trim_end_matches("/SKILL.md")
                .ends_with(skill.name()),
            "the last segment of a skill path is the frontmatter's name"
        );
    }

    #[test]
    fn the_digest_is_of_the_bytes_and_in_the_form_the_extension_has() {
        let skill = Skill {
            frontmatter: Vec::new(),
            text: "abc",
            mentions: &[],
        };
        // the sha-256 of "abc", from fips 180-2's own example
        assert_eq!(
            skill.digest(),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(skill.size(), 3);
    }

    #[test]
    fn frontmatter_this_cannot_read_exactly_is_refused_by_line() {
        for (text, expected) in [
            ("# no frontmatter\n", "does not open"),
            ("---\nname: a\n", "no closing"),
            ("---\nname: a\nname: b\n---\n", "twice"),
            ("---\nname: a\ndescription: \"quoted\"\n---\n", "\"quoted\""),
            ("---\nname: a\ndescription: a: b\n---\n", "a: b"),
            ("---\nname: a\ndescription: x #y\n---\n", "x #y"),
            ("---\nname: a\nmetadata:\n  k: v\n---\n", "metadata:"),
            ("---\nname: A\ndescription: x\n---\n", "`A`"),
            ("---\nname: a--b\ndescription: x\n---\n", "`a--b`"),
            ("---\nname: a\n---\n", "no `description`"),
            ("---\ndescription: x\n---\n", "no `name`"),
        ] {
            let refused = read(text).expect_err(text);
            assert!(
                refused.contains(expected),
                "{text:?} was refused as {refused}"
            );
        }
    }

    #[test]
    fn a_value_some_yaml_reads_as_other_than_a_string_is_refused() {
        for value in [
            "null",
            "Null",
            "~",
            "true",
            "False",
            "yes",
            "No",
            "on",
            "OFF",
            "y",
            "n",
            "=",
            "1",
            "+1",
            "1.0",
            "1e3",
            "1_000",
            "0x10",
            "0o17",
            "0b101",
            "0755",
            ".inf",
            "+.inf",
            ".NaN",
            "1:20",
            "1:20.5",
            "2026-01-01",
            "2026-1-1",
            "2026-01-01T10:00:00Z",
            "2026-01-01 10:00:00",
            "a:",
        ] {
            let text = format!("---\nname: a\ndescription: {value}\n---\n");
            let refused = read(Box::leak(text.into_boxed_str()))
                .expect_err("a value that is not a string to some YAML");
            assert!(
                refused.contains(&format!("`description: {value}`"))
                    && refused.contains("something other than its text"),
                "{value:?} was refused as {refused}"
            );
        }
        // and what reads as its text in every YAML is served as it is
        for value in [
            "a debugger for python",
            "3 things to know",
            "2026 notes",
            "version 1.0 of it",
            "x:y",
            "on the stack",
            "yesterday",
            "2026-01-01 was a thursday",
            "null and void",
        ] {
            let text = format!("---\nname: a\ndescription: {value}\n---\n");
            let skill = read(Box::leak(text.into_boxed_str()))
                .unwrap_or_else(|refused| panic!("{value:?} was refused as {refused}"));
            assert_eq!(skill.field("description"), Some(value));
        }
    }

    #[test]
    fn a_windows_checkout_reads_the_same() {
        let skill = read("---\r\nname: a\r\ndescription: x\r\n---\r\nbody\r\n")
            .expect("a crlf file is the same frontmatter");
        assert_eq!(skill.field("description"), Some("x"));
    }
}
