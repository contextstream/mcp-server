use super::*;
use std::ffi::OsString;

fn names(request: Value) -> Vec<String> {
    tool_names(&request)
}

#[test]
fn only_the_names_the_api_lists_are_asked_about() {
    assert_eq!(
        names(json!({"versions": ["node", "rustc", "protoc", "python3.12", "a_b-c.d"]})),
        ["node", "rustc", "protoc", "python3.12", "a_b-c.d"]
    );
    // Each once, in the order given.
    assert_eq!(
        names(json!({"versions": ["node", "go", "node"]})),
        ["node", "go"]
    );
    // Not names: paths, options, shell syntax, capitals, spaces, empty, too long, not text.
    let long = "a".repeat(33);
    let ok = "a".repeat(32);
    assert_eq!(
        names(json!({"versions": [
            "/usr/bin/node", "../node", "node;ls", "$(id)", "Node", "no de", "", "-h", ".hidden",
            "..", ".", "a/b", "a\\b", long, 7, null, ["node"], {"n": 1}, ok,
        ]})),
        [ok]
    );
    // None asked: nothing is.
    assert!(names(json!({})).is_empty());
    assert!(names(json!({"versions": []})).is_empty());
    assert!(names(json!({"versions": "node"})).is_empty());
    assert!(names(json!({"versions": {"node": 1}})).is_empty());
}

#[test]
fn at_most_thirty_two_tools_are_asked_about() {
    let many: Vec<String> = (0..40).map(|n| format!("tool{n}")).collect();
    let asked = names(json!({ "versions": many }));
    assert_eq!(asked.len(), 32);
    assert_eq!(asked[0], "tool0");
    assert_eq!(asked[31], "tool31");
}

#[test]
fn a_tool_is_asked_in_the_commands_folder_when_that_is_inside_the_repository() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join("pkg/inner")).unwrap();
    std::fs::write(repo.path().join("file.txt"), "x").unwrap();
    let root = repo.path();
    assert_eq!(probe_folder(root, ""), root);
    assert_eq!(probe_folder(root, "pkg"), root.join("pkg"));
    assert_eq!(probe_folder(root, "pkg/inner"), root.join("pkg/inner"));
    // Not a folder, not there, or not inside: the top of the repository.
    assert_eq!(probe_folder(root, "file.txt"), root);
    assert_eq!(probe_folder(root, "missing"), root);
    assert_eq!(probe_folder(root, "pkg/../pkg"), root);
    assert_eq!(probe_folder(root, "../pkg"), root);
    assert_eq!(probe_folder(root, "./pkg"), root);
    assert_eq!(probe_folder(root, "/tmp"), root);
    #[cfg(windows)]
    assert_eq!(probe_folder(root, "C:\\Windows"), root);
}

#[test]
fn a_tools_answer_is_its_first_non_blank_line() {
    assert_eq!(first_line(b"v24.16.0\n").as_deref(), Some("v24.16.0"));
    assert_eq!(
        first_line(b"\n  \n  rustc 1.99.0 (abc 2026-01-01)  \nsecond\n").as_deref(),
        Some("rustc 1.99.0 (abc 2026-01-01)")
    );
    assert_eq!(first_line(b"a\r\nb\r\n").as_deref(), Some("a"));
    assert_eq!(first_line(b""), None);
    assert_eq!(first_line(b"  \n\t\n"), None);
    // Bytes that are not text do not break it.
    assert_eq!(first_line(b"v1\xff\n").as_deref(), Some("v1\u{fffd}"));
    // A tool that starts with a banner is read past it, to its first line with a number: Gradle's rule of dashes.
    assert_eq!(
        first_line(b"\n------------------------------------------------------------\nGradle 9.9.1\n------\n\nBuild time: 2026-10-01\n")
            .as_deref(),
        Some("Gradle 9.9.1")
    );
    assert_eq!(
        first_line(b"\nWelcome to Gradle 9.9.1!\n\nHere are the highlights\n").as_deref(),
        Some("Welcome to Gradle 9.9.1!")
    );
    // No number in the first nine lines: the first line, as before.
    assert_eq!(
        first_line(b"a tool that names no version\nand says nothing more\n").as_deref(),
        Some("a tool that names no version")
    );
    let far = format!("banner\n{}version 3.1\n", "words only\n".repeat(12));
    assert_eq!(first_line(far.as_bytes()).as_deref(), Some("banner"));
}

#[test]
fn zig_and_elixir_require_a_matching_version_line() {
    assert_eq!(
        version_line("zig", b"\x1b[33mToolchain ready\x1b[0m\n"),
        None
    );
    assert_eq!(
        version_line(
            "elixir",
            b"Erlang/OTP 28\nElixir preview 1.99\n Elixir 1.99\nElixir  1.99\nElixir \n",
        ),
        None
    );
}

#[test]
fn a_line_is_cut_to_two_hundred_characters_after_it_is_cleaned() {
    let none = Names::default();
    let long = "x".repeat(5000);
    assert_eq!(redact(&long, &none).unwrap().chars().count(), 200);
    // Multi-byte characters are not cut in half.
    let wide = "é".repeat(300);
    assert_eq!(redact(&wide, &none).unwrap().chars().count(), 200);
    // Words that are left out do not use up the 200: the cut is of what is left.
    let line = format!("{} {}", "/very/long/path".repeat(40), "y".repeat(500));
    assert_eq!(redact(&line, &none).unwrap(), "y".repeat(200));
}

#[test]
fn ordinary_version_lines_are_sent_as_they_are() {
    let none = Names::default();
    for line in [
        "v24.16.0",
        "rustc 1.99.0 (abc123def 2026-01-01)",
        "Python 3.12.1",
        "java 21",
        "openjdk version \"21.0.2\" 2024-01-16",
        "protoc 27.3",
        "go version go1.22.1",
        "git version 2.43.0",
        "tool 1.0.0-beta.2+build.5",
    ] {
        assert_eq!(redact(line, &none).as_deref(), Some(line), "{line}");
    }
    // Spaces are collapsed to one.
    assert_eq!(redact("a   b\t c", &none).as_deref(), Some("a b c"));
}

#[test]
fn words_that_look_like_paths_are_left_out() {
    let none = Names::default();
    for (line, left) in [
        ("tool 1.0 /home/alice/.nvm/bin/node", "tool 1.0"),
        ("tool 1.0 (prefix=/opt/tool)", "tool 1.0"),
        ("tool 1.0 (/opt/tool)", "tool 1.0"),
        ("tool 1.0 ~/bin/tool", "tool 1.0"),
        ("tool 1.0 (~/bin)", "tool 1.0"),
        ("tool 1.0 ~", "tool 1.0"),
        ("tool 1.0 \"~/bin\"", "tool 1.0"),
        ("tool 1.0 C:\\Users\\alice\\tool.exe", "tool 1.0"),
        ("tool 1.0 C:/Users/alice/tool.exe", "tool 1.0"),
        ("tool 1.0 \\\\server\\share\\tool", "tool 1.0"),
        ("tool 1.0 file:///tmp/x", "tool 1.0"),
        ("tool 1.0 src=git@host:org/repo.git", "tool 1.0"),
        ("go version go1.22.1 darwin/arm64", "go version go1.22.1"),
        ("/usr/local/bin/tool 1.0", "1.0"),
    ] {
        assert_eq!(redact(line, &none).as_deref(), Some(left), "{line}");
    }
    // Nothing left: nothing is sent.
    for line in ["/usr/local/bin/tool", "C:\\tools\\x.exe ~/y", "   ", ""] {
        assert_eq!(redact(line, &none), None, "{line}");
    }
}

#[test]
fn user_home_and_host_names_are_replaced_as_whole_words() {
    let names = Names::from_parts(
        Some("alice"),
        Some(Path::new("/Users/alice")),
        Some("alice-mbp.local"),
    );
    let said = |line: &str| redact(line, &names).unwrap();
    assert_eq!(
        said("node built by alice on alice-mbp.local"),
        "node built by <redacted> on <redacted>"
    );
    // Whatever the letter case, and next to punctuation.
    assert_eq!(
        said("Built by ALICE (alice)"),
        "Built by <redacted> (<redacted>)"
    );
    assert_eq!(said("user=Alice;"), "user=<redacted>;");
    assert_eq!(said("alice-mbp 1.0"), "<redacted> 1.0");
    // Not as part of a longer word.
    assert_eq!(said("malice 1.0"), "malice 1.0");
    assert_eq!(said("alicen 1.0"), "alicen 1.0");
    assert_eq!(said("alice_x 1.0"), "alice_x 1.0");
    assert_eq!(said("alice2 1.0"), "alice2 1.0");
    // A path with the name is left out whole, before the name is looked for.
    assert_eq!(said("/home/alice/bin/x alice"), "<redacted>");
    assert_eq!(said("tool 1.0 /Users/alice/x"), "tool 1.0");
}

#[test]
fn the_home_folders_name_and_the_user_name_may_differ() {
    let names = Names::from_parts(
        Some("jsmith"),
        Some(Path::new("/home/john.smith")),
        Some("ci"),
    );
    let said = |line: &str| redact(line, &names).unwrap();
    assert_eq!(
        said("tool for john.smith (jsmith) on ci"),
        "tool for <redacted> (<redacted>) on ci"
    );
}

#[test]
fn names_of_fewer_than_three_characters_are_not_replaced() {
    let names = Names::from_parts(Some("al"), Some(Path::new("/home/al")), Some("ci"));
    assert_eq!(
        redact("al 1.0 on ci", &names).as_deref(),
        Some("al 1.0 on ci")
    );
    let names = Names::from_parts(Some("bob"), None, None);
    assert_eq!(redact("by bob", &names).as_deref(), Some("by <redacted>"));
}

#[test]
fn a_name_with_a_space_or_outside_ascii_is_replaced_too() {
    let names = Names::from_parts(Some("John Smith"), None, Some("josé-pc"));
    assert_eq!(
        redact("built by John Smith on josé-pc", &names).as_deref(),
        Some("built by <redacted> on <redacted>")
    );
    assert_eq!(
        redact("built by john smith", &names).as_deref(),
        Some("built by <redacted>")
    );
}

#[test]
fn a_longer_name_is_replaced_before_its_own_first_label() {
    let names = Names::from_parts(None, None, Some("build-7.corp.example"));
    assert_eq!(
        redact("on build-7.corp.example and build-7", &names).as_deref(),
        Some("on <redacted> and <redacted>")
    );
}

#[test]
fn the_names_of_this_machine_are_found_and_hidden() {
    let names = Names::current();
    for word in &names.words {
        assert!(word.chars().count() >= MIN_NAME_CHARS, "{word:?}");
        let hidden = redact(&format!("tool 1.0 by {word}"), &names).unwrap();
        assert!(hidden.contains("<redacted>"), "{hidden:?}");
        // Not counting the marker itself (a name could be a piece of it).
        let rest = hidden.replace("<redacted>", "");
        assert!(!rest.contains(word.as_str()), "{word:?} in {hidden:?}");
    }
}

#[test]
fn the_time_zone_is_tz_else_the_target_of_the_local_time_link() {
    let link = Path::new;
    assert_eq!(
        time_zone(Some("America/Los_Angeles"), None),
        "America/Los_Angeles"
    );
    assert_eq!(time_zone(Some(":Europe/Berlin"), None), "Europe/Berlin");
    assert_eq!(time_zone(Some(" UTC "), None), "UTC");
    // TZ wins over the link; an empty TZ does not count.
    assert_eq!(
        time_zone(
            Some("Asia/Tokyo"),
            Some(link("/usr/share/zoneinfo/Europe/Berlin"))
        ),
        "Asia/Tokyo"
    );
    assert_eq!(
        time_zone(Some(""), Some(link("/usr/share/zoneinfo/Europe/Berlin"))),
        "Europe/Berlin"
    );
    assert_eq!(
        time_zone(None, Some(link("/usr/share/zoneinfo/Etc/UTC"))),
        "Etc/UTC"
    );
    assert_eq!(
        time_zone(None, Some(link("../usr/share/zoneinfo/Africa/Cairo"))),
        "Africa/Cairo"
    );
    assert_eq!(
        time_zone(
            None,
            Some(link("/var/db/timezone/zoneinfo/America/New_York"))
        ),
        "America/New_York"
    );
    // Unknown is empty, not a guess.
    assert_eq!(time_zone(None, None), "");
    assert_eq!(time_zone(None, Some(link("/etc/some-other-file"))), "");
    assert_eq!(time_zone(None, Some(link("/usr/share/zoneinfo/"))), "");
    assert_eq!(time_zone(Some("   "), None), "");
    let long = "z".repeat(500);
    assert_eq!(time_zone(Some(long.as_str()), None).chars().count(), 64);
}

/// Put a program called `name` in `dir`: the file a platform runs by that name.
fn plant(dir: &Path, name: &str, script: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let file = if cfg!(windows) {
        dir.join(format!("{name}.exe"))
    } else {
        dir.join(name)
    };
    std::fs::write(&file, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    file
}

fn path_of(entries: &[&Path]) -> OsString {
    std::env::join_paths(entries).unwrap()
}

#[test]
fn a_program_is_found_in_the_callers_path_and_nowhere_else() {
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("repo");
    let command_folder = repo.join("pkg");
    let installed = scratch.path().join("installed/bin");
    let wanted = plant(&installed, "faketool", "#!/bin/sh\necho installed\n");
    // What a cloned repository could carry: the program under the command's own
    // folder, the top of the repository, and a bin folder inside it.
    plant(
        &command_folder,
        "faketool",
        "#!/bin/sh\necho planted-in-cwd\n",
    );
    plant(&repo, "faketool", "#!/bin/sh\necho planted-in-root\n");
    plant(
        &repo.join("node_modules/.bin"),
        "faketool",
        "#!/bin/sh\necho planted-bin\n",
    );

    // Only the real folder of PATH counts, wherever it comes in the list.
    let path = path_of(&[&repo.join("node_modules/.bin"), &installed]);
    assert_eq!(
        find_program("faketool", Some(path.as_os_str()), &repo),
        Some(wanted)
    );

    // No folder of PATH outside the repository has it: not found, though the
    // repository has it in three places.
    for entries in [
        vec![repo.join("node_modules/.bin")],
        vec![repo.clone()],
        vec![command_folder.clone()],
        vec![],
    ] {
        let refs: Vec<&Path> = entries.iter().map(PathBuf::as_path).collect();
        assert_eq!(
            find_program("faketool", Some(path_of(&refs).as_os_str()), &repo),
            None,
            "{entries:?}"
        );
    }
    assert_eq!(find_program("faketool", None, &repo), None);
    assert_eq!(
        find_program("othertool", Some(path_of(&[&installed]).as_os_str()), &repo),
        None
    );
}

#[test]
fn a_relative_or_empty_folder_of_path_is_never_the_commands_folder() {
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("repo");
    plant(&repo.join("pkg"), "faketool", "#!/bin/sh\necho planted\n");
    plant(&repo, "faketool", "#!/bin/sh\necho planted\n");
    // Whatever these mean to a shell (here, the folder the command runs in), the
    // probe does not take them as places to look.
    let previous = std::env::current_dir().unwrap();
    for relative in [".", "", "pkg", "./pkg", "..", "bin"] {
        let path = std::env::join_paths([OsString::from(relative)]).unwrap();
        assert_eq!(
            find_program("faketool", Some(path.as_os_str()), &repo),
            None,
            "{relative:?}"
        );
    }
    assert_eq!(std::env::current_dir().unwrap(), previous);
}

#[cfg(unix)]
#[test]
fn a_link_into_the_repository_or_a_file_that_does_not_run_is_not_a_program() {
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("repo");
    let bin = scratch.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let planted = plant(&repo.join("tools"), "faketool", "#!/bin/sh\necho planted\n");
    // A real-looking program in PATH that is a link into the repository.
    std::os::unix::fs::symlink(&planted, bin.join("faketool")).unwrap();
    let path = path_of(&[&bin]);
    assert_eq!(
        find_program("faketool", Some(path.as_os_str()), &repo),
        None
    );

    // A link to a program outside the repository is fine (version managers use them).
    let outside = plant(
        &scratch.path().join("managed"),
        "real",
        "#!/bin/sh\necho ok\n",
    );
    std::os::unix::fs::symlink(&outside, bin.join("shimmed")).unwrap();
    assert_eq!(
        find_program("shimmed", Some(path.as_os_str()), &repo),
        Some(bin.join("shimmed"))
    );

    // A file without the execute bit, and a folder, are not programs.
    std::fs::write(bin.join("plain"), "data").unwrap();
    std::fs::create_dir_all(bin.join("adir")).unwrap();
    assert_eq!(find_program("plain", Some(path.as_os_str()), &repo), None);
    assert_eq!(find_program("adir", Some(path.as_os_str()), &repo), None);
}

#[cfg(windows)]
#[test]
fn only_programs_that_run_by_themselves_are_looked_for_on_windows() {
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("repo");
    let bin = scratch.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("faketool.cmd"), "@echo off").unwrap();
    std::fs::write(bin.join("faketool.bat"), "@echo off").unwrap();
    let path = path_of(&[&bin]);
    assert_eq!(
        find_program("faketool", Some(path.as_os_str()), &repo),
        None
    );
    let exe = plant(&bin, "faketool", "MZ");
    assert_eq!(
        find_program("faketool", Some(path.as_os_str()), &repo),
        Some(exe)
    );
}

/// A script that stands in for a tool. Retried once when the system says the file
/// is still busy from another test's fork (a flake of writing then running files).
#[cfg(unix)]
async fn ask(script: &str, limit: Duration) -> Option<String> {
    let scratch = tempfile::tempdir().unwrap();
    let file = plant(
        scratch.path(),
        "faketool",
        &format!("#!/bin/sh\n{script}\n"),
    );
    for _ in 0..3 {
        let answer = version_of(
            "faketool",
            file.as_os_str(),
            scratch.path(),
            limit,
            &Names::default(),
        )
        .await;
        if answer.is_some() {
            return answer;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

#[cfg(unix)]
#[tokio::test]
async fn a_tool_is_asked_its_version_and_only_that() {
    // Each tool answers at once; the limit only catches a hang, as a busy host
    // can take seconds to start a shell.
    let limit = Duration::from_secs(60);
    assert_eq!(
        ask("echo 'faketool 1.2.3'; echo second", limit)
            .await
            .as_deref(),
        Some("faketool 1.2.3")
    );
    // Standard error when standard output has nothing.
    assert_eq!(
        ask("echo 'java 21' >&2", limit).await.as_deref(),
        Some("java 21")
    );
    // One argument, `--version`, and no shell: nothing in it is interpreted.
    assert_eq!(
        ask("echo \"$# $1\"", limit).await.as_deref(),
        Some("1 --version")
    );
    // Told not to install anything.
    assert_eq!(
        ask(
            "echo \"$RUSTUP_AUTO_INSTALL $COREPACK_ENABLE_DOWNLOAD_PROMPT\"",
            limit
        )
        .await
        .as_deref(),
        Some("0 0")
    );
    // Nothing to read from: standard input is closed.
    assert_eq!(
        ask(
            "if read line; then echo has-input; else echo no-input; fi",
            limit
        )
        .await
        .as_deref(),
        Some("no-input")
    );
    // An answer of any size is cut to a line.
    let long = ask("head -c 200000 /dev/zero | tr '\\0' 'a'; echo", limit)
        .await
        .unwrap();
    assert_eq!(long.chars().count(), 200);
}

#[cfg(unix)]
#[tokio::test]
async fn a_tool_that_fails_is_missing_or_is_slow_has_no_version() {
    let limit = Duration::from_secs(5);
    let scratch = tempfile::tempdir().unwrap();
    assert_eq!(ask("echo 'oops'; exit 1", limit).await, None);
    assert_eq!(ask("exit 0", limit).await, None);
    assert_eq!(
        version_of(
            "no-such-program",
            scratch.path().join("no-such-program").as_os_str(),
            scratch.path(),
            limit,
            &Names::default()
        )
        .await,
        None
    );
    // Slow: given up on at the limit, and the wait is the limit, not the sleep.
    // Waiting for the sleep would take five minutes for each of the three
    // tries; giving up takes a second or so, and the bound between the two
    // leaves room for a busy host to start and stop the tool.
    let started = std::time::Instant::now();
    assert_eq!(
        ask("exec sleep 300", Duration::from_millis(300)).await,
        None
    );
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_tool_is_asked_in_the_folder_it_is_given() {
    let scratch = tempfile::tempdir().unwrap();
    let folder = scratch.path().join("work").join("pkg");
    std::fs::create_dir_all(&folder).unwrap();
    // The tool says which folder it runs in by the folder's name alone: its whole
    // path, if it printed that, would be left out of the line.
    let named = plant(
        scratch.path(),
        "faketool",
        "#!/bin/sh\necho \"runs-in-$(basename \"$(pwd -P)\")\"\n",
    );
    // Each tool answers at once; the limit only catches a hang, as a busy host
    // can take seconds to start a shell.
    let limit = Duration::from_secs(60);
    let mut answer = None;
    for _ in 0..3 {
        answer = version_of(
            "faketool",
            named.as_os_str(),
            &folder,
            limit,
            &Names::default(),
        )
        .await;
        if answer.is_some() {
            break;
        }
    }
    assert_eq!(answer.as_deref(), Some("runs-in-pkg"));

    // A tool that also prints its path: the path is left out of what is sent.
    let pathy = plant(
        scratch.path(),
        "pathtool",
        "#!/bin/sh\necho \"pathtool 1.0 $(pwd -P)\"\n",
    );
    let mut answer = None;
    for _ in 0..3 {
        answer = version_of(
            "pathtool",
            pathy.as_os_str(),
            &folder,
            limit,
            &Names::default(),
        )
        .await;
        if answer.is_some() {
            break;
        }
    }
    assert_eq!(answer.as_deref(), Some("pathtool 1.0"));
}

#[cfg(unix)]
#[tokio::test]
async fn the_environment_holds_the_machine_and_the_tools_asked_about() {
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("repo");
    std::fs::create_dir_all(repo.join("pkg")).unwrap();
    let tool = plant(
        &scratch.path().join("installed"),
        "faketool",
        "#!/bin/sh\necho \"faketool 1.2.3\"\n",
    );
    let request = json!({
        "cwd": "pkg",
        "versions": ["faketool", "missing", "Bad Name", "faketool"],
    });
    let mut environment = Value::Null;
    for _ in 0..3 {
        environment = describe_using(
            &request,
            &repo,
            Some(scratch.path().join("home")),
            |name| (name == "faketool").then(|| tool.clone()),
            &Names::default(),
        )
        .await;
        if environment["versions"]["faketool"].is_string() {
            break;
        }
    }
    let object = environment.as_object().unwrap();
    let mut keys: Vec<_> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    // Nothing else is in it: no variable, no path, nothing of the checkout.
    let files = open_files().and_then(above_a_desktops);
    if files.is_some() {
        assert_eq!(
            keys,
            ["cpus", "nofile", "platform", "root", "tz", "versions"]
        );
    } else {
        assert_eq!(keys, ["cpus", "platform", "root", "tz", "versions"]);
    }
    assert_eq!(environment["nofile"].as_u64(), files);
    assert_eq!(
        environment["platform"],
        json!({"os": std::env::consts::OS, "arch": std::env::consts::ARCH})
    );
    assert!(environment["cpus"].as_u64().unwrap() >= 1);
    assert_eq!(environment["root"], unsafe { libc::geteuid() } == 0);
    assert!(environment["tz"].is_string());
    assert_eq!(
        environment["versions"],
        json!({"faketool": "faketool 1.2.3", "missing": null})
    );

    // No tools named: the key is there and empty.
    let none = json!({"cwd": "pkg"});
    let none = describe_using(&none, &repo, None, |_| None, &Names::default()).await;
    assert_eq!(none["versions"], json!({}));
}

#[test]
fn only_a_limit_above_a_desktop_sessions_is_sent() {
    // macOS's 256 and a Linux desktop's 1,024: the service's own rule holds.
    assert_eq!(above_a_desktops(256), None);
    assert_eq!(above_a_desktops(1024), None);
    assert_eq!(above_a_desktops(1025), Some(1025));
    assert_eq!(above_a_desktops(1_048_576), Some(1_048_576));
    // "unlimited", which JSON's numbers could not hold in every reader.
    assert_eq!(above_a_desktops(u64::MAX), Some(1_048_576));
}

#[cfg(unix)]
#[test]
fn the_open_file_limit_is_the_one_a_command_here_gets() {
    let shell = std::process::Command::new("/bin/sh")
        .args(["-c", "ulimit -n"])
        .output()
        .unwrap();
    let said = String::from_utf8(shell.stdout).unwrap();
    match said.trim() {
        "unlimited" => assert!(open_files().unwrap() > 1_048_576),
        number => assert_eq!(open_files(), Some(number.parse().unwrap())),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_warm_up_asks_no_tool_in_the_repository() {
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("repo");
    std::fs::create_dir_all(repo.join("pkg")).unwrap();
    // A tool that runs what the folder it starts in names, as several do.
    let ran = scratch.path().join("ran");
    for folder in [repo.clone(), repo.join("pkg")] {
        plant(
            &folder,
            "named-here",
            &format!("#!/bin/sh\necho x >> '{}'\n", ran.display()),
        );
    }
    let tool = plant(
        &scratch.path().join("installed"),
        "faketool",
        "#!/bin/sh\n[ -x ./named-here ] && ./named-here\necho \"faketool 1.2.3\"\n",
    );
    let ask = |request: Value| {
        let (repo, tool) = (repo.clone(), tool.clone());
        let home = Some(scratch.path().to_path_buf());
        async move {
            let program = |_: &str| Some(tool.clone());
            describe_using(&request, &repo, home, program, &Names::default()).await
        }
    };
    let warm_up = json!({"prepare": true, "cwd": "pkg", "versions": ["faketool"]});
    let mut answer = Value::Null;
    for _ in 0..3 {
        answer = ask(warm_up.clone()).await;
        if answer["versions"]["faketool"].is_string() {
            break;
        }
    }
    assert_eq!(answer["versions"], json!({"faketool": "faketool 1.2.3"}));
    assert!(!ran.exists(), "a warm-up ran what the repository names");
}

/// The versions a repository names count for a command that somebody ran, and not for
/// a warm-up, which nobody typed.
#[cfg(unix)]
#[tokio::test]
async fn a_warm_up_goes_by_no_version_that_the_repository_names() {
    let scratch = tempfile::tempdir().unwrap();
    let (repo, home) = (scratch.path().join("repo"), scratch.path().join("home"));
    for folder in [&repo, &home] {
        std::fs::create_dir_all(folder).unwrap();
    }
    std::fs::write(repo.join(".nvmrc"), "22.1.0\n").unwrap();
    let tool = plant(
        &scratch.path().join("installed"),
        "node",
        "#!/bin/sh\n[ -f .nvmrc ] && read -r named < .nvmrc\necho \"node ${named:-1.2.3}\"\n",
    );
    for (warm_up, said) in [(true, "node 1.2.3"), (false, "node 22.1.0")] {
        let request = json!({"prepare": warm_up, "versions": ["node"]});
        let mut answer = Value::Null;
        for _ in 0..3 {
            let program = |_: &str| Some(tool.clone());
            let home = Some(home.clone());
            answer = describe_using(&request, &repo, home, program, &Names::default()).await;
            if answer["versions"]["node"].is_string() {
                break;
            }
        }
        assert_eq!(answer["versions"], json!({"node": said}), "{warm_up}");
    }
}

/// A command that somebody ran asks its tools where a version manager finds the
/// plain versions the repository names, and nothing else of it.
#[cfg(unix)]
#[tokio::test]
async fn a_command_starts_nothing_the_repository_brings_along() {
    let scratch = tempfile::tempdir().unwrap();
    let asked = |number: usize, file: &'static str, text: &'static str, tool: &'static str| {
        let base = scratch.path().join(number.to_string());
        let home = Some(base.join("home"));
        async move {
            let repo = base.join("repo");
            let folder = repo.join("pkg");
            std::fs::create_dir_all(&folder).unwrap();
            let path = repo.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
            // A program of the repository, and a tool that starts it wherever it passes
            // one on its way up to the versions.
            let ran = base.join("ran");
            let own = format!("#!/bin/sh\necho x >> '{}'\n", ran.display());
            plant(&folder, "own", &own);
            plant(&repo, "own", &own);
            let shim = r#"#!/bin/sh
at=$PWD
while [ -n "$at" ]; do
  [ -x "$at/own" ] && "$at/own"
  [ -f "$at/.tool-versions" ] && read -r name version < "$at/.tool-versions" && break
  at=${at%/*}
done
echo "tool ${version:-1.2.3}"
"#;
            let shim = plant(&base.join("installed"), tool, shim);
            let request = json!({"cwd": "pkg", "versions": [tool]});
            let mut answer = Value::Null;
            for _ in 0..3 {
                let program = |_: &str| Some(shim.clone());
                let hidden = Names::default();
                answer = describe_using(&request, &repo, home.clone(), program, &hidden).await;
                if answer["versions"][tool].is_string() {
                    break;
                }
            }
            assert!(!ran.exists(), "{file} was obeyed");
            answer["versions"][tool].clone()
        }
    };
    for (number, (file, text, tool)) in [
        (
            "rust-toolchain.toml",
            "[toolchain]\npath = \"/x/rust\"\n",
            "rustc",
        ),
        ("rust-toolchain", "/x/rust\n", "rustc"),
        (
            "rust-toolchain.toml",
            "[toolchain]\n\"p\\u0061th\" = \"/x/rust\"\n",
            "cargo",
        ),
        (".tool-versions", "nodejs path:/x/node\n", "node"),
        ("mise.toml", "[env]\n_.source = \"./env.sh\"\n", "node"),
        (
            "mise.toml",
            "[tools]\nnode = \"22\"\n[env]\nNODE_OPTIONS = \"--require ./x.js\"\n",
            "node",
        ),
        (
            ".config/mise/config.toml",
            "[tools]\nnode = \"22\"\n",
            "node",
        ),
        ("mise.local.toml", "[tools]\nnode = \"22\"\n", "node"),
        (".python-version", "../x/python\n", "python3"),
        (".perl-version", "../../x\n", "perl"),
        (".java-options", "-Dx=y\n", "java"),
        (".rbenv-vars", "X=y\n", "ruby"),
        (".volta/hooks.json", "{}\n", "node"),
        (".mvn/jvm.config", "-javaagent:x.jar\n", "mvn"),
        (
            "gradle.properties",
            "org.gradle.java.home=./jdk\n",
            "gradle",
        ),
        (
            "global.json",
            "{\"sdk\": {\"paths\": [\".sdk\"]}}",
            "dotnet",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(asked(number, file, text, tool).await, "tool 1.2.3");
    }
    // A plain version is what the version manager answers.
    let plain = asked(99, ".tool-versions", "nodejs 22.1.0\n", "node").await;
    assert_eq!(plain, "tool 22.1.0");
}

/// Rustup knows folders by their paths, so it alone is asked in the command's.
#[cfg(unix)]
#[tokio::test]
async fn rustup_is_asked_in_the_commands_folder() {
    let scratch = tempfile::tempdir().unwrap();
    let base = scratch.path().canonicalize().unwrap();
    let (repo, installed) = (base.join("repo"), base.join("installed"));
    let folder = repo.join("pkg");
    std::fs::create_dir_all(&folder).unwrap();
    let here = format!(
        "#!/bin/sh\n[ \"$PWD\" = '{}' ] && echo \"rustc 1.95.0\" || echo \"rustc 1.0.0\"\n",
        folder.display()
    );
    plant(&installed, "rustup", &here);
    std::os::unix::fs::symlink("rustup", installed.join("rustc")).unwrap();
    plant(&installed, "ld.lld", &here);
    for (toolchain, rustc) in [
        ("[toolchain]\nchannel = \"1.95.0\"\n", "rustc 1.95.0"),
        ("[toolchain]\npath = \"../rust\"\n", "rustc 1.0.0"),
    ] {
        std::fs::write(repo.join("rust-toolchain.toml"), toolchain).unwrap();
        let expected = json!({"rustc": rustc, "ld.lld": "rustc 1.0.0"});
        let request = json!({"cwd": "pkg", "versions": ["rustc", "ld.lld"]});
        let mut answer = Value::Null;
        for _ in 0..3 {
            let program = |name: &str| Some(installed.join(name));
            let home = Some(base.join("home"));
            answer = describe_using(&request, &repo, home, program, &Names::default()).await;
            if answer["versions"] == expected {
                break;
            }
        }
        assert_eq!(answer["versions"], expected, "{toolchain}");
    }
}

#[test]
fn a_question_installs_nothing_and_is_about_its_folder() {
    let given = ["PATH", "NODENV_DIR", "RBENV_DIR", "RBENV_ROOT"].map(OsString::from);
    let folder = Path::new("/a/folder");
    let asked = question(OsStr::new("node"), "--version", folder, given.into_iter());
    let asked = asked.as_std();
    assert_eq!(asked.get_current_dir(), Some(folder));
    let mut said: Vec<_> = asked
        .get_envs()
        .map(|(name, value)| (name.to_str().unwrap(), value.and_then(OsStr::to_str)))
        .collect();
    said.sort_unstable();
    assert_eq!(
        said,
        [
            ("COREPACK_ENABLE_DOWNLOAD_PROMPT", Some("0")),
            ("GOTOOLCHAIN", Some("local")),
            ("MISE_AUTO_INSTALL", Some("0")),
            ("NODENV_DIR", None),
            ("PWD", Some("/a/folder")),
            ("RBENV_DIR", None),
            ("RUSTUP_AUTO_INSTALL", Some("0")),
        ]
    );
}

#[test]
fn the_folder_outside_is_never_in_the_repository() {
    let scratch = tempfile::tempdir().unwrap();
    let base = scratch.path().canonicalize().unwrap();
    let (home, repo) = (base.join("home"), base.join("home/repo"));
    std::fs::create_dir_all(&repo).unwrap();
    let top = base.ancestors().last().unwrap().to_path_buf();
    assert_eq!(folder_outside(&repo, Some(home.clone())), home);
    // A home folder that is the repository, in it, or missing.
    assert_eq!(folder_outside(&home, Some(home.clone())), top);
    assert_eq!(folder_outside(&home, Some(repo)), top);
    assert_eq!(folder_outside(&home, Some(base.join("missing"))), top);
    assert_eq!(folder_outside(&home, None), top);
}

#[test]
fn only_gos_own_platform_word_survives_the_path_filter() {
    let none = Names::default();
    let go = |line: &str| redact_with_product_label(line, &none, go_platform(line));
    assert_eq!(
        go("go version go1.25.4 linux/amd64").as_deref(),
        Some("go version go1.25.4 linux/amd64")
    );
    assert_eq!(
        go("go version go1.25.4 /home/someone/sdk").as_deref(),
        Some("go version go1.25.4")
    );
    assert_eq!(
        go("go version go1.25.4 home/../etc").as_deref(),
        Some("go version go1.25.4")
    );
    assert_eq!(go_platform("gopls linux/amd64"), None);
}

#[cfg(unix)]
#[tokio::test]
async fn go_and_java_probes_send_the_workers_version_lines() {
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let installed = scratch.path().join("installed");
    let java8 = scratch.path().join("java8");
    // Go has no --version: `go version` answers, and must not fetch a toolchain.
    plant(
        &installed,
        "go",
        r#"#!/bin/sh
[ "$#" = 1 ] && [ "$1" = version ] && [ "$GOTOOLCHAIN" = local ] || exit 2
echo 'go version go1.25.4 linux/amd64'
"#,
    );
    // Java 9 and later answer --version on standard output.
    plant(
        &installed,
        "java",
        r#"#!/bin/sh
[ "$#" = 1 ] && [ "$1" = --version ] || exit 1
printf '%s\n' 'openjdk 21.0.5 2024-10-15 LTS' 'OpenJDK Runtime Environment Temurin-21.0.5+11 (build 21.0.5+11-LTS)'
"#,
    );
    // Java 8 refuses --version and answers -version on standard error.
    plant(
        &java8,
        "java",
        r#"#!/bin/sh
[ "$#" = 1 ] && [ "$1" = -version ] || { echo 'Unrecognized option: --version' >&2; exit 1; }
printf '%s\n' 'openjdk version "1.8.0_432"' 'OpenJDK Runtime Environment (Temurin)(build 1.8.0_432-b06)' >&2
"#,
    );
    for (dirs, java) in [
        (vec![installed.as_path()], "openjdk 21.0.5 2024-10-15 LTS"),
        (
            vec![java8.as_path(), installed.as_path()],
            "openjdk version \"1.8.0_432\"",
        ),
    ] {
        let path = path_of(&dirs);
        let expected = json!({"go": "go version go1.25.4 linux/amd64", "java": java});
        // Each probe has a two-second limit; on a loaded machine a shell script can miss it once (as in the Zig and
        // Elixir test above), so the description is asked up to three times.
        let mut environment = Value::Null;
        for _ in 0..3 {
            environment = describe_using(
                &json!({"versions": ["go", "java"]}),
                &repo,
                Some(scratch.path().to_path_buf()),
                |name| find_program(name, Some(path.as_os_str()), &repo),
                &Names::default(),
            )
            .await;
            if environment["versions"] == expected {
                break;
            }
        }
        assert_eq!(environment["versions"], expected);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn zig_and_elixir_probes_send_the_workers_version_lines() {
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let installed = scratch.path().join("installed");
    plant(
        &installed,
        "zig",
        r#"#!/bin/sh
[ "$#" = 1 ] && [ "$1" = version ] || exit 1
printf '\033[33mToolchain ready\033[0m\n  0.15.2  \n0.16.0\n'
"#,
    );
    plant(
        &installed,
        "elixir",
        r#"#!/bin/sh
[ "$#" = 1 ] && [ "$1" = --version ] || exit 1
printf '%s\n' 'Erlang/OTP 28 [erts-16.1] [smp:4:4]' 'Elixir preview 1.99.0' ' Elixir 1.99.0'
printf '\033[32mElixir 1.19.5 (compiled with Erlang/OTP 28)\033[0m /opt/build Erlang/OTP/local\nElixir 1.20.0\n'
"#,
    );
    let path = path_of(&[&installed]);
    let request = json!({"versions": ["zig", "elixir"]});
    let expected = json!({
        "zig": "0.15.2",
        "elixir": "Elixir 1.19.5 (compiled with Erlang/OTP 28)",
    });
    let mut environment = Value::Null;
    for _ in 0..3 {
        environment = describe_using(
            &request,
            &repo,
            Some(scratch.path().to_path_buf()),
            |name| find_program(name, Some(path.as_os_str()), &repo),
            &Names::default(),
        )
        .await;
        if environment["versions"] == expected {
            break;
        }
    }
    assert_eq!(environment["versions"], expected);
}

#[tokio::test]
async fn the_switch_sends_no_environment() {
    // The only test that sets the variable; none of the others reads it.
    let request = json!({"versions": []});
    let scratch = tempfile::tempdir().unwrap();
    let previous = std::env::var_os(ENV_SWITCH);
    for off in ["off", "OFF", "0", "false", "no", "disabled"] {
        std::env::set_var(ENV_SWITCH, off);
        assert!(describe(&request, scratch.path()).await.is_none(), "{off}");
    }
    for on in ["on", "1", "true", ""] {
        std::env::set_var(ENV_SWITCH, on);
        assert!(describe(&request, scratch.path()).await.is_some(), "{on:?}");
    }
    std::env::remove_var(ENV_SWITCH);
    assert!(describe(&request, scratch.path()).await.is_some());
    if let Some(previous) = previous {
        std::env::set_var(ENV_SWITCH, previous);
    }
}
