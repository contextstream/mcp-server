//! The owner's rule: nothing users can inspect names the cloud providers the
//! service runs on. This repository is public, so that is every tracked file,
//! its path included. The names are built from parts, so this file states
//! none of them on its own; it is the one file not read.
//!
//! Every exception is an `Allowance` below, with the reason it is not the
//! service naming its provider. An allowance that no longer matches any line
//! fails the test too, so the list never outlives what it excuses.

use std::path::{Path, PathBuf};

/// Each name is a token: the letters around it are not letters or digits
/// (`_`, `-`, `.` and `/` end a token), so an identifier, a flag, a host or
/// a path that holds it is caught too. The first is a word of its own.
fn names() -> Vec<(&'static str, String)> {
    vec![
        ("edge", ["cloud", "flare"].concat()),
        ("storage", ["r", "2"].concat()),
        ("cloud", ["a", "ws"].concat()),
        ("host", ["o", "vh"].concat()),
    ]
}

struct Allowance {
    /// The paths it covers: a file, or a folder ending in '/'.
    paths: &'static [&'static str],
    /// Which name it allows (the first item of a `names()` pair).
    name: &'static str,
    /// The line must hold one of these; empty: any line of those paths.
    with: &'static [&'static str],
    /// Why this is not the service naming its provider.
    why: &'static str,
}

const ALLOWANCES: &[Allowance] = &[
    // The user's own credentials and code, which the client recognizes.
    Allowance {
        paths: &[""],
        name: "cloud",
        with: &[".aws", "access key", "documented example"],
        why: "a user's own cloud credentials: the credential folder the client never reads, and the access keys \
              its secret filters look for",
    },
    Allowance {
        paths: &["crates/mcp-client/src/client.rs"],
        name: "cloud",
        with: &["_access_key_pair"],
        why: "the secret filter's check for a user's access key pair",
    },
    Allowance {
        paths: &["crates/mcp-client/src/frames_tests.rs"],
        name: "cloud",
        with: &["SECRET_ACCESS_KEY"],
        why: "a credential variable a user's environment may hold, which frames never carry",
    },
    Allowance {
        paths: &["crates/mcp-tools/src/domains/review_capsule.rs"],
        name: "cloud",
        with: &["_KEY", "_SECRET", "aws_secret", "key pattern", "key capture", "aws_key"],
        why: "the review capsule's secret scrubber: the patterns of a user's access keys",
    },
    Allowance {
        paths: &["crates/mcp-tools/src/domains/media_tests.rs"],
        name: "cloud",
        with: &["refuses_", "aws_secret_access_key="],
        why: "a user's credentials file, which media indexing refuses",
    },
    Allowance {
        paths: &[
            "crates/mcp-tools/src/domains/capsule_tests.rs",
            "crates/mcp-tools/src/domains/lookup_tests.rs",
            "crates/mcp-tools/src/domains/memory_tests.rs",
            "crates/mcp-tools/src/domains/qa.rs",
            "crates/mcp-tools/src/domains/reference_resolution_tests.rs",
            "crates/mcp-tools/src/domains/skill.rs",
            "crates/mcp-tools/src/domains/search_tests.rs",
        ],
        name: "cloud",
        with: &[],
        why: "tests that stand for a person's notes, decisions and repositories: the name is the user's content",
    },
    Allowance {
        paths: &["crates/mcp-server/src/hook_handlers/package_bouncer.rs"],
        name: "cloud",
        with: &["-sdk"],
        why: "a package a user's code may depend on",
    },
    Allowance {
        paths: &[
            "Cargo.lock",
            "Cargo.toml",
            "scripts/release/macos-link-stubs/README.md",
            "docs/release.md",
        ],
        name: "cloud",
        with: &["-lc", "_lc_"],
        why: "the name of a cryptography library this binary depends on",
    },
    Allowance {
        paths: &["scripts/release/gate.Dockerfile"],
        name: "cloud",
        with: &["public.ecr."],
        why: "the public registry the release gate's pinned base image is pulled from",
    },
    Allowance {
        paths: &["Dockerfile.http-gateway"],
        name: "cloud",
        with: &["access_key_id", "secret_access_key", "ACCESS_KEY_ID", "SECRET_ACCESS_KEY"],
        why: "the S3 protocol's standard credential names, which sccache reads for any S3-compatible cache a \
              self-hosted build passes",
    },
    // Values the API sends or reads, which only the API can rename.
    Allowance {
        paths: &[
            "crates/mcp-client/src/client.rs",
            "crates/mcp-server/src/transport/http.rs",
            "crates/mcp-types/src/config.rs",
        ],
        name: "host",
        with: &["-west\"", "-east\""],
        why: "two tenant-home region names the API sends",
    },
    Allowance {
        paths: &[
            "crates/mcp-types/src/acceleration_layer.rs",
            "crates/mcp-tools/src/domains/atlas_warm_cache.rs",
        ],
        name: "storage",
        with: &["\"r2\""],
        why: "the API's name for the warm cache's object-storage layer, and the metric label that repeats it; \
              rename both with the API",
    },
    Allowance {
        paths: &[
            "crates/mcp-tools/src/domains/media.rs",
            "crates/mcp-tools/src/domains/media_tests.rs",
        ],
        name: "cloud",
        with: &["_profile\""],
        why: "a field of the API's media extraction, read but shown as `profile=`; rename with the API",
    },
    // Ids in tests.
    Allowance {
        paths: &[
            "crates/mcp-tools/src/domains/search_tests.rs",
            "crates/mcp-server/src/hook_handlers/antigravity.rs",
            "crates/mcp-server/src/link.rs",
            "crates/mcp-server/tests/setup_keep_claude_auto_memory.rs",
        ],
        name: "storage",
        with: &["\"r2\"", "for r2", "qa-r2-"],
        why: "a test's ids: the second result or request (r1, r2, ...) and test project names",
    },
    // The release tooling's secrets, until they are renamed (the list is in the commit that added this).
    Allowance {
        paths: &["scripts/release/mcp_release.py"],
        name: "storage",
        with: &["MCP_RELEASE_R2_", "\"r2-probe\""],
        why: "the names the release tooling's secrets and probe step still have; read only when the new names \
              are not set",
    },
    Allowance {
        paths: &["scripts/release/test_mcp_release.py"],
        name: "storage",
        with: &["MCP_RELEASE_R2_", "\"r2-probe\""],
        why: "the test that the old secret and step names are still read",
    },
    Allowance {
        paths: &[".github/workflows/release.yml"],
        name: "edge",
        with: &["RELEASE_BUCKET_ENDPOINT: https://"],
        why: "the disabled GitHub release workflow's bucket endpoint, built from a secret; it goes when the \
              secret holding the whole endpoint exists",
    },
    Allowance {
        paths: &[".github/workflows/release.yml"],
        name: "storage",
        with: &["RELEASE_BUCKET_ENDPOINT: https://", "secrets.R2_", "vars.R2_"],
        why: "the disabled GitHub release workflow's secrets and variable, until they are renamed",
    },
    Allowance {
        paths: &[".github/workflows/release.yml"],
        name: "cloud",
        with: &["AWS_", "aws s3api", "aws --version"],
        why: "the S3 client that workflow runs, and the credential variables it reads",
    },
    Allowance {
        paths: &[".github/scripts/test_workflows.py"],
        name: "storage",
        with: &["\"R2_ACCESS_KEY_ID\"", "\"R2_SECRET_ACCESS_KEY\""],
        why: "the test that the disabled GitHub release workflow still reads its secrets",
    },
    Allowance {
        paths: &[".github/scripts/test_workflows.py"],
        name: "cloud",
        with: &["\"aws s3api"],
        why: "the test that the disabled GitHub release workflow publishes through the S3 API",
    },
];

fn token_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

fn holds(line: &str, id: &str, name: &str) -> bool {
    let haystack = line.to_ascii_lowercase();
    let needle = name.to_ascii_lowercase();
    if id == "edge" {
        return haystack.contains(&needle);
    }
    let mut from = 0;
    while let Some(found) = haystack[from..].find(&needle) {
        let start = from + found;
        let end = start + needle.len();
        let before = haystack[..start].chars().next_back();
        let after = haystack[end..].chars().next();
        if !before.is_some_and(token_char) && !after.is_some_and(token_char) {
            return true;
        }
        from = end;
    }
    false
}

fn covers(allowance: &Allowance, path: &str) -> bool {
    allowance.paths.iter().any(|covered| {
        covered.is_empty()
            || *covered == path
            || (covered.ends_with('/') && path.starts_with(covered))
    })
}

/// The indexes of the allowances that excuse this line.
fn allowed(id: &str, path: &str, line: &str) -> Vec<usize> {
    ALLOWANCES
        .iter()
        .enumerate()
        .filter(|(_, allowance)| {
            allowance.name == id
                && covers(allowance, path)
                && (allowance.with.is_empty()
                    || allowance.with.iter().any(|with| line.contains(with)))
        })
        .map(|(index, _)| index)
        .collect()
}

const THIS_FILE: &str = "crates/mcp-server/tests/no_cloud_provider_names.rs";

/// Every tracked file, by `git ls-files`; without git (a source tree with no
/// history), every file but build output.
fn files(root: &Path) -> Vec<String> {
    let listed = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output();
    if let Ok(output) = listed {
        if output.status.success() && !output.stdout.is_empty() {
            return String::from_utf8_lossy(&output.stdout)
                .split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .collect();
        }
    }
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !(entry.file_type().is_dir()
                && matches!(name.as_ref(), ".git" | "target" | "node_modules"))
        })
        .flatten()
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            entry
                .path()
                .strip_prefix(root)
                .ok()
                .map(|path| path.to_string_lossy().replace('\\', "/"))
        })
        .collect()
}

#[test]
fn nothing_users_can_inspect_names_a_cloud_provider() {
    let root: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let names = names();
    let mut found = Vec::new();
    let mut used = vec![false; ALLOWANCES.len()];
    let mut check = |path: &str, number: usize, line: &str, found: &mut Vec<String>| {
        for (id, name) in &names {
            if holds(line, id, name) {
                let excused = allowed(id, path, line);
                if excused.is_empty() {
                    found.push(format!("{path}:{number}: {}", line.trim()));
                }
                for index in excused {
                    used[index] = true;
                }
            }
        }
    };
    for path in files(&root) {
        if path == THIS_FILE {
            continue;
        }
        // The path itself is something users read.
        check(&path, 0, &path, &mut found);
        let Ok(bytes) = std::fs::read(root.join(&path)) else {
            continue;
        };
        // Binary files, as git tells them: a NUL in the first 8000 bytes.
        if bytes.iter().take(8000).any(|byte| *byte == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (index, line) in text.lines().enumerate() {
            check(&path, index + 1, line, &mut found);
        }
    }
    let stale: Vec<&str> = ALLOWANCES
        .iter()
        .zip(&used)
        .filter(|(_, used)| !**used)
        .map(|(allowance, _)| allowance.why)
        .collect();
    assert!(
        found.is_empty(),
        "{} line(s) name a cloud provider:\n{}",
        found.len(),
        found.join("\n")
    );
    assert!(
        stale.is_empty(),
        "allowance(s) that excuse nothing any more; remove them:\n{}",
        stale.join("\n")
    );
}
