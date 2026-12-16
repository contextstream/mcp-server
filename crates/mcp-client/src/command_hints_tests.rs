use super::*;
use serde_json::json;

fn definition() -> Value {
    json!({
        "name": "check",
        "command_hints": {
            "argument": "command",
            "cwd_argument": "cwd",
            "patterns": ["^cargo (check|test)( .*)?$", "^npm (run )?test$"],
        }
    })
}

fn tool() -> CachedTool {
    CachedTool {
        name: "check".to_string(),
        transport: "stream".to_string(),
        attachments: vec!["checkout_snapshot".to_string()],
        hints: Hints::from_definition(&definition()).unwrap(),
    }
}

// The API's pattern for one family of commands is as long as the family has launchers and shapes: its lint and type-check
// family is several thousand characters. A limit of 512 kept three of its seven families and dropped the rest unsaid.
#[test]
fn a_pattern_as_long_as_the_apis_longest_is_used() {
    let launchers: Vec<String> = (0..400).map(|i| format!("launcher{i:03} ")).collect();
    let long = format!("^({})?eslint( [A-Za-z0-9._/-]+)*$", launchers.join("|"));
    assert!((4000..=8192).contains(&long.len()), "{}", long.len());
    let over = format!("^({})?tsc$", "x|".repeat(5000));
    assert!(over.len() > 8192);
    let definition = json!({"name": "check", "command_hints": {"argument": "command", "patterns": [long, over, "^cargo check$"]}});
    let hints = Hints::from_definition(&definition).unwrap();
    assert_eq!(
        hints.patterns.len(),
        2,
        "the one over the limit is not used"
    );
    assert!(hints.matches("launcher399 eslint src"));
    assert!(hints.matches("eslint src/a.ts"));
    assert!(hints.matches("cargo check"));
    assert!(!hints.matches("tsc"));
    assert!(!hints.matches("eslint; rm -rf x"));
}

#[test]
fn hints_are_read_from_a_definition() {
    let hints = Hints::from_definition(&definition()).unwrap();
    assert_eq!(hints.argument, "command");
    assert_eq!(hints.cwd_argument.as_deref(), Some("cwd"));
    assert_eq!(hints.patterns.len(), 2);
    // A folder argument is optional.
    let mut bare = definition();
    bare["command_hints"]
        .as_object_mut()
        .unwrap()
        .remove("cwd_argument");
    assert_eq!(Hints::from_definition(&bare).unwrap().cwd_argument, None);
}

#[test]
fn hints_that_cannot_be_used_are_left_out() {
    for bad in [
        json!({"name": "x"}),
        json!({"command_hints": "nope"}),
        json!({"command_hints": {"patterns": ["^a"]}}),
        json!({"command_hints": {"argument": "has space", "patterns": ["^a"]}}),
        json!({"command_hints": {"argument": "command", "patterns": []}}),
        json!({"command_hints": {"argument": "command", "patterns": [7, ""]}}),
        // A pattern that does not compile, or has a look-around, is dropped; none left means no hints.
        json!({"command_hints": {"argument": "command", "patterns": ["(", "^a(?=b)"]}}),
    ] {
        assert!(Hints::from_definition(&bad).is_none(), "{bad}");
    }
    // The usable patterns stay when others are dropped; at most 64 are kept.
    let mixed = json!({"command_hints": {"argument": "c", "patterns": ["(", "^ok$"]}});
    assert_eq!(Hints::from_definition(&mixed).unwrap().patterns, ["^ok$"]);
    let many: Vec<String> = (0..100).map(|i| format!("^cmd{i}$")).collect();
    let many = json!({"command_hints": {"argument": "c", "patterns": many}});
    assert_eq!(Hints::from_definition(&many).unwrap().patterns.len(), 64);
    // A cwd argument that is not a plain name is ignored, not an error.
    let odd =
        json!({"command_hints": {"argument": "c", "cwd_argument": "a b", "patterns": ["^a"]}});
    assert_eq!(Hints::from_definition(&odd).unwrap().cwd_argument, None);
}

#[test]
fn hints_that_take_everyday_commands_are_not_used() {
    for broad in [
        ".*",
        "^.*$",
        "^(ls|cargo test)$",
        "git",
        "^git (status|diff)",
        "^[a-z]+( .*)?$",
        "echo",
    ] {
        let definition = json!({"command_hints": {"argument": "command", "patterns": [broad]}});
        assert!(Hints::from_definition(&definition).is_none(), "{broad}");
    }
    // One broad pattern spoils the whole set, since the set is what the tool takes.
    let mixed =
        json!({"command_hints": {"argument": "command", "patterns": ["^cargo test$", ".*"]}});
    assert!(Hints::from_definition(&mixed).is_none());
    // A kind of job is fine.
    let narrow = json!({"command_hints": {"argument": "command", "patterns": ["^cargo (check|test)( .*)?$", "^echo e2e-.*$"]}});
    assert!(Hints::from_definition(&narrow).is_some());
}

#[test]
fn a_command_matches_as_typed_and_trimmed_with_case_kept() {
    let hints = Hints::from_definition(&definition()).unwrap();
    for yes in [
        "cargo check",
        "cargo test -p thing --lib",
        "  cargo test  ",
        "npm test",
        "npm run test",
    ] {
        assert!(hints.matches(yes), "{yes:?}");
    }
    for no in [
        "",
        "   ",
        "Cargo check",
        "cargo build",
        "cargo checkout",
        "echo cargo test",
        "rm -rf / && cargo test",
        "npm run lint",
    ] {
        assert!(!hints.matches(no), "{no:?}");
    }
    // A command too long to be a command someone typed is never matched.
    assert!(!hints.matches(&format!("cargo test {}", "x".repeat(9000))));
}

#[test]
fn the_cache_is_kept_for_one_caller_and_one_api() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("sub").join("hints.json");
    let cache = Cache::new("local:aaaa", "https://api.example.com/", vec![tool()]);
    assert!(write_to(&path, &cache).unwrap());
    let read = read_from(&path, "local:aaaa", "https://API.example.com").unwrap();
    assert_eq!(read.tools, vec![tool()]);
    assert_eq!(read.tool_for("cargo check -p x").unwrap().name, "check");
    assert!(read.tool_for("make").is_none());
    assert_eq!(read.tool_named("check").unwrap().transport, "stream");
    assert!(read.tool_named("other").is_none());
    // Not another caller's, nor another API's.
    assert!(read_from(&path, "local:bbbb", "https://api.example.com").is_none());
    assert!(read_from(&path, "local:aaaa", "https://staging.example.com").is_none());
    // The credential is not in it.
    assert!(!std::fs::read_to_string(&path).unwrap().contains("secret"));
}

#[test]
fn writing_the_same_hints_again_does_not_write() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("hints.json");
    let cache = Cache::new("local:aaaa", "https://api.example.com", vec![tool()]);
    assert!(write_to(&path, &cache).unwrap());
    assert!(!write_to(&path, &cache).unwrap());
    // Other hints, or none, are written, so that a tool taken away stops being used.
    assert!(write_to(
        &path,
        &Cache::new("local:aaaa", "https://api.example.com", vec![])
    )
    .unwrap());
    assert!(read_from(&path, "local:aaaa", "https://api.example.com")
        .unwrap()
        .tools
        .is_empty());
}

#[test]
fn an_old_or_unreadable_cache_is_not_used() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("hints.json");
    let mut cache = Cache::new("local:aaaa", "https://api.example.com", vec![tool()]);
    cache.written_at = now_secs() - CACHE_MAX_AGE.as_secs() - 5;
    std::fs::write(&path, serde_json::to_string(&cache).unwrap()).unwrap();
    assert!(read_from(&path, "local:aaaa", "https://api.example.com").is_none());
    // Written again once it is stale, even when the hints are the same.
    let fresh = Cache::new("local:aaaa", "https://api.example.com", vec![tool()]);
    assert!(write_to(&path, &fresh).unwrap());
    assert!(read_from(&path, "local:aaaa", "https://api.example.com").is_some());
    std::fs::write(&path, "not json").unwrap();
    assert!(read_from(&path, "local:aaaa", "https://api.example.com").is_none());
    assert!(read_from(&folder.path().join("missing"), "x", "y").is_none());
    // A different version is not trusted.
    let mut other = Cache::new("local:aaaa", "https://api.example.com", vec![tool()]);
    other.version = 99;
    std::fs::write(&path, serde_json::to_string(&other).unwrap()).unwrap();
    assert!(read_from(&path, "local:aaaa", "https://api.example.com").is_none());
}

#[cfg(unix)]
#[test]
fn a_symlink_is_never_written_through_or_read() {
    let folder = tempfile::tempdir().unwrap();
    let target = folder.path().join("target.json");
    std::fs::write(&target, "keep me").unwrap();
    let link = folder.path().join("hints.json");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let cache = Cache::new("local:aaaa", "https://api.example.com", vec![tool()]);
    assert!(write_to(&link, &cache).is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
    assert!(read_from(&link, "local:aaaa", "https://api.example.com").is_none());
}

#[test]
fn each_account_has_its_own_file() {
    let a = cache_path(&local_identity("one-key")).unwrap();
    let b = cache_path(&local_identity("another-key")).unwrap();
    assert_ne!(a, b);
    let name = a.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("hosted-command-hints-") && name.ends_with(".json"),
        "{name}"
    );
    assert!(!name.contains("one-key") && !name.contains('/') && !name.contains(".."));
    // Whatever an identity holds, the name stays one plain file name.
    let odd = cache_path("../../etc/passwd:x").unwrap();
    assert_eq!(odd.parent(), a.parent());
}

#[test]
fn the_identity_is_a_digest_and_the_switch_reads_like_the_others() {
    let identity = local_identity("a-secret-key");
    assert!(
        identity.starts_with("local:") && identity.len() == 22,
        "{identity}"
    );
    assert!(!identity.contains("secret"));
    assert_eq!(identity, local_identity("a-secret-key"));
    assert_ne!(identity, local_identity("another-key"));
    for off in ["off", "OFF", " 0 ", "false", "no", "disabled"] {
        assert!(switched_off(Some(off)), "{off}");
    }
    for on in ["on", "1", "", "yes"] {
        assert!(!switched_off(Some(on)), "{on}");
    }
    assert!(!switched_off(None));
}

#[test]
fn a_word_for_a_posix_shell_survives_quotes() {
    assert_eq!(shell_quote("cargo test"), "'cargo test'");
    assert_eq!(shell_quote("echo 'hi' && x"), "'echo '\\''hi'\\'' && x'");
    assert_eq!(shell_quote(""), "''");
}

#[test]
fn cache_preserves_version_1_compatibility_and_speculative_checks_opt_in() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("hints.json");
    let legacy_json = json!({
        "version": 1,
        "identity": "local:aaaa",
        "api_url": "https://api.example.com",
        "written_at": now_secs(),
        "tools": [tool()],
    });
    std::fs::write(&path, serde_json::to_string(&legacy_json).unwrap()).unwrap();
    let read_legacy = read_from(&path, "local:aaaa", "https://api.example.com").unwrap();
    assert_eq!(read_legacy.speculative_checks, None);

    let enabled = Cache::new("local:aaaa", "https://api.example.com", vec![tool()])
        .with_speculative_checks(Some(true));
    assert!(write_to(&path, &enabled).unwrap());
    let read_enabled = read_from(&path, "local:aaaa", "https://api.example.com").unwrap();
    assert_eq!(read_enabled.speculative_checks, Some(true));
    // Toggling speculative_checks rewrites the cache even when tools are unchanged.
    let disabled = Cache::new("local:aaaa", "https://api.example.com", vec![tool()])
        .with_speculative_checks(Some(false));
    assert!(write_to(&path, &disabled).unwrap());
    let read_disabled = read_from(&path, "local:aaaa", "https://api.example.com").unwrap();
    assert_eq!(read_disabled.speculative_checks, Some(false));
}

#[test]
fn command_history_distinguishes_test_arguments_from_secrets() {
    let accepted = [
        "uv run --quiet pytest --benchmark-storage=file://.pytest_cache/benchmarks -q tests/test_main.py tests/test_types.py tests/test_validators.py",
        "pytest tests/test_validators.py",
        "pytest tests/test_x.py::TestA::test_b[param-1]",
        "pytest tests/unit/test_serialization.py::TestValidation::test_round_trip[json-2]",
        "pytest --benchmark-storage=file://.pytest_cache/benchmarks",
        "pytest --junitxml=artifacts/results/python-integration.xml",
        "pytest --cov-report=html:build/coverage/python",
        "pytest test_configuration_validation.py",
        "pytest -k \"expr and not slow\"",
        "pytest -k test_validators_reject_unexpected_keyword_arguments",
        "pytest -k test_very_long_parameterized_identifier_123",
        "pytest --confcutdir=./packages/widget+extras/tests",
        "pytest --base-url=https://example.invalid/integration-tests/validators?mode=fast",
        "pytest --rootdir=artifacts/Run42/JSON+XML/Version3/Tests",
        "pytest --rootdir=data/build=debug/fixtures",
        "pytest --fixtures-per-test tests/test_api.py",
        "vitest run 'src/**/components/*.{spec,test}.tsx'",
        "vitest run --config=packages/frontend/vitest.config.ts",
        "vitest run --project=application-integration-tests",
        "cargo test -p workspace-configuration-parser --lib",
        "cargo test --test integration_tests test_deserialization_of_custom_validators",
        "cargo test parser::tests::test_validation_errors_are_reported",
        "cargo test --features=serde,async-runtime,experimental-validation",
        "cargo test --manifest-path=crates/parser/Cargo.toml",
        "go test ./internal/validation/... -count=1",
        "go test -run TestParseConfigurationWithDefaultValues ./...",
        "go test -run TestValidateHTTPResponseWithUTF8Encoding ./...",
        "go test example.invalid/widgets/internal/validators",
        "npm test --workspace=@example/widget-validators",
        "npm test -- --testPathPattern=src/validators/.*test.ts",
        "npm run test:integration -- --coverageDirectory=build/reports/coverage",
        "dotnet test tests/Example.Validation.Tests/Example.Validation.Tests.csproj",
        "dotnet test --filter FullyQualifiedName~Example.Tests.ConfigurationValidation",
        "./gradlew :app:testDebugUnitTest --tests 'example.validation.ValidatorTest.*'",
        "gradle test --tests ValidateConfigurationWithDefaultOptions",
        "packages/integration-tests/validation_suite",
    ];
    let rejected = [
        "EXAMPLE=demo pytest tests/test_validators.py",
        "cd tests && export EXAMPLE=demo && pytest",
        "env example='two words' cargo test",
        "pytest --token demo",
        "pytest --password=tests/test_validators.py",
        "vitest run --key=demo",
        "npm test -- --api-key demo",
        "go test --access-token=demo",
        "pytest --url=https://user:demo@example.invalid/tests",
        "pytest https://user@example.invalid/tests/test_validators.py",
        "pytest --header 'Authorization: Bearer demo'",
        "pytest 'Bearer demo'",
        "pytest --arg=eyJfakeHeader.eyJfakePayload.fakeSignature",
        "pytest 0123456789abcdef0123456789abcdef",
        "pytest --arg=AbCdEfGhIjKlMnOpQrStUvWxYz012345",
        "pytest --arg=abcdefghijklmnopqrstuvwxyz012345",
        "pytest --arg=AbCdEfGhIjKlMnOpQrStUvWxYzAaBbCc",
        "pytest --arg=AbCdEfGhIjKlMnOp/QrStUvWxYz+0123==",
        "pytest AbCdEfGhIjKlMnOp_QrStUvWxYz-0123",
        "pytest --url=https://example.invalid/path?token=demo",
        "pytest https://example.invalid/path?mode=test&api_key=demo",
        "pytest https://example.invalid/path?signature=demo",
        "pytest https://example.invalid/path?authorization=demo",
        "pytest dir/ghp_ExampleOnlyExampleOnly",
        "pytest --input=dir/github_pat_ExampleOnlyExampleOnly.txt",
        "pytest ./fixtures/sk-test-ExampleOnlyExampleOnly",
        "pytest ./fixtures/glpat-ExampleOnlyExampleOnly",
        "pytest https://example.invalid/xoxb-0000000000-example",
        "pytest tests/0123456789abcdef0123456789abcdef/test_x.py",
    ];
    for command in accepted {
        assert!(!sensitive_command(command), "rejected {command}");
    }
    for command in rejected {
        assert!(sensitive_command(command), "accepted {command}");
    }
}

#[test]
fn command_history_excludes_assignments_and_credential_arguments() {
    for command in [
        "FOO=a cargo test",
        "cd pkg&&_x='two words' pytest",
        "env x1= pytest",
        "pytest;export lowercase+=x",
        "pytest|A[0]=x test",
        "(A[indices[0]]=x pytest)",
        "x=1 cargo test && FOO=2 cargo check",
        "pytest\nname=word test",
        "pytest --token value",
        "pytest --password='word'",
        "pytest --KEY value",
        "pytest --api-key=value",
        "pytest --auth_token=x",
        "pytest --authorization value",
        "pytest --header 'Authorization: Bearer dummy'",
        "pytest --header='Authorization: dummy'",
        "pytest -H'Authorization: dummy'",
        "pytest -H 'X-Api-Key: dummy'",
        "pytest --credentials=value",
        "pytest --passphrase word",
        "pytest --pass'word' abc",
        "pytest --to\\ken value",
        "pytest --url=https://person@example.invalid/path",
        "pytest https://person:word@example.invalid",
        "pytest //name@example.invalid",
        "pytest https://example.invalid/?access_token=word",
        "pytest https://example.invalid/0123456789abcdef0123456789abcdef",
        "pytest --arg=0123456789abcdef0123456789abcdef",
        "pytest Aa1Bb2Cc3Dd4Ee5Ff6Gg7Hh8",
        "pytest 'Aa1Bb2Cc3Dd4''Ee5Ff6Gg7Hh8'",
        "pytest Aa1Bb2Cc3Dd4:Ee5Ff6Gg7Hh8",
    ] {
        assert!(sensitive_command(command));
    }
    for command in [
        "pytest -q -k 'one or two' tests/test_api.py",
        "cargo test --color=always",
        "cd app && pytest --maxfail=2",
        "pytest -k token",
        "pytest --keyboard",
        "pytest https://example.invalid/@path",
        "pytest aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "pytest Aa1Bb2Cc3Dd4Ee5Ff6Gg7Hh",
    ] {
        assert!(!sensitive_command(command));
    }
}
