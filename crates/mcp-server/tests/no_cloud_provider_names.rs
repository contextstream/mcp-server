//! The owner's rule: nothing users can inspect names the cloud providers the
//! service runs on. This repository is public, so that is every file under
//! crates/, the CHANGELOG and docs/. The names are built from parts, so this
//! file holds none of them.
//!
//! Allowed: a provider name that is the user's own (the secret filter's
//! access-key patterns, and user content in the tests that stand for a
//! person's notes), and the two region names the API sends in its tenant-home
//! header, which only the API can rename.

use std::path::{Path, PathBuf};

struct Name {
    text: String,
    ignore_case: bool,
    whole_word: bool,
}

fn names() -> Vec<Name> {
    let name = |text: String, ignore_case, whole_word| Name {
        text,
        ignore_case,
        whole_word,
    };
    vec![
        name(["cloud", "flare"].concat(), true, false),
        name(["r2", ".dev"].concat(), true, false),
        name(["R", "2"].concat(), false, true),
        name(["A", "WS"].concat(), false, true),
        name(["o", "vh"].concat(), true, true),
    ]
}

/// Files whose tests stand for a person's own notes and decisions, where the
/// name is the user's content, not the service's provider.
const USER_CONTENT_FIXTURES: &[&str] = &[
    "crates/mcp-tools/src/domains/capsule_tests.rs",
    "crates/mcp-tools/src/domains/lookup_tests.rs",
    "crates/mcp-tools/src/domains/memory_tests.rs",
    "crates/mcp-tools/src/domains/qa.rs",
    "crates/mcp-tools/src/domains/reference_resolution_tests.rs",
    "crates/mcp-tools/src/domains/skill.rs",
];

/// Files that name the API's tenant-home regions.
const REGION_VOCABULARY: &[&str] = &[
    "crates/mcp-client/src/client.rs",
    "crates/mcp-server/src/transport/http.rs",
    "crates/mcp-types/src/config.rs",
];

fn allowed(name: &str, path: &str, line: &str) -> bool {
    let aws_name = ["A", "WS"].concat();
    let region_prefix = ["o", "vh"].concat();
    if name == aws_name {
        let users_own = ["access key", "key pattern", "documented example"]
            .iter()
            .any(|phrase| line.contains(phrase));
        return users_own || USER_CONTENT_FIXTURES.contains(&path);
    }
    if name == region_prefix {
        let regions = [
            format!("{region_prefix}-west"),
            format!("{region_prefix}-east"),
        ];
        let rest = regions
            .iter()
            .fold(line.to_ascii_lowercase(), |rest, region| {
                rest.replace(region, "")
            });
        return REGION_VOCABULARY.contains(&path) && !rest.contains(&region_prefix);
    }
    false
}

fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn holds(line: &str, name: &Name) -> bool {
    let (haystack, needle) = if name.ignore_case {
        (line.to_ascii_lowercase(), name.text.to_ascii_lowercase())
    } else {
        (line.to_string(), name.text.clone())
    };
    let mut from = 0;
    while let Some(found) = haystack[from..].find(&needle) {
        let start = from + found;
        let end = start + needle.len();
        let before = haystack[..start].chars().next_back();
        let after = haystack[end..].chars().next();
        if !name.whole_word || (!before.is_some_and(word_char) && !after.is_some_and(word_char)) {
            return true;
        }
        from = end;
    }
    false
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut found = vec![root.join("CHANGELOG.md")];
    for dir in ["crates", "docs"] {
        for entry in walkdir::WalkDir::new(root.join(dir)) {
            let entry = entry.expect("walk");
            if entry.file_type().is_file() {
                found.push(entry.into_path());
            }
        }
    }
    found
}

#[test]
fn nothing_users_can_inspect_names_a_cloud_provider() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let names = names();
    let mut found = Vec::new();
    for file in files(&root) {
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let path = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        for (number, line) in text.lines().enumerate() {
            for name in &names {
                if holds(line, name) && !allowed(&name.text, &path, line) {
                    found.push(format!("{path}:{}: {}", number + 1, line.trim()));
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "{} line(s) name a cloud provider:\n{}",
        found.len(),
        found.join("\n")
    );
}
