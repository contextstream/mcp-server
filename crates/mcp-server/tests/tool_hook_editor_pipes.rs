//! The tool hook as an editor sees it: an editor waits for EOF on the hook's
//! stdout and stderr (and reads its exit status), so a process the hook
//! leaves behind that keeps either pipe open is a wait the person sees.
//!
//! Measurements, not checks: run with `--ignored --nocapture
//! --test-threads=1`, on an optimized build (`--profile release-fast`) for
//! the timings a person gets: a debug build's hook needs many times the CPU
//! and ends later under contention. Each prints lines that start with
//! `PIPES|`.
//! - the detached sender of the hook's compliance events: its standard
//!   streams, its command line, its process group, and whether its event
//!   arrives when the hook's process group is killed after the answer;
//! - a sender that cannot be started: the hook's answer is the same;
//! - a storm of tool calls against an API that never answers an event: how
//!   many senders are alive at once, and for how long;
//! - the latest end of the hook's process with its answer held to its
//!   limit, many hooks at once on two CPUs beside busy loops.
#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SESSION: &str = "pipes-session";
const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "33333333-3333-4333-8333-333333333333";
const API_KEY: &str = "loopback-pipes-key";
const TAG_ENV: &str = "PIPES_MEASUREMENT_TAG";

/// How the fake API answers a compliance event.
#[derive(Clone, Copy)]
enum Events {
    After(Duration),
    Never,
}

/// A fake API: compliance events as `events` says; the gate's policy (push
/// gate on) at once and its receipt check (no receipt) after
/// `receipt_delay`; anything else at once with an empty success.
struct Api {
    url: String,
    /// Compliance events whose body arrived whole, with the key they carried.
    delivered: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Api {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so it sees the stop and lets its socket go.
        let _ = std::net::TcpStream::connect(self.url.trim_start_matches("http://"));
    }
}

/// As many descriptors as the system lets this process have: hundreds of
/// hooks, each with its pipes and fake API, run from it.
fn raise_descriptor_limit() {
    // SAFETY: an all-zero rlimit is a valid buffer.
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: limit is a valid buffer for the call.
    unsafe {
        libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit);
        limit.rlim_cur = limit.rlim_max;
        libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
    }
}

fn api(events: Events, receipt_delay: Duration) -> Api {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (kept, stopped) = (delivered.clone(), stop.clone());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            if stopped.load(Ordering::SeqCst) {
                break;
            }
            let (kept, stopped) = (kept.clone(), stopped.clone());
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let header = |name: &str| {
                    head.lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.trim()
                                .eq_ignore_ascii_case(name)
                                .then(|| value.trim().to_string())
                        })
                        .unwrap_or_default()
                };
                let length: usize = header("content-length").parse().unwrap_or(0);
                let mut body = vec![0u8; length];
                if stream.read_exact(&mut body).is_err() {
                    return;
                }
                let body = if path.contains("/compliance/") {
                    kept.lock().unwrap().push(header("x-api-key"));
                    match events {
                        Events::After(delay) => std::thread::sleep(delay),
                        Events::Never => {
                            while !stopped.load(Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_millis(50));
                            }
                            return;
                        }
                    }
                    json!({ "data": {} })
                } else if path.contains("/gate-policy") {
                    json!({"success": true, "data": {
                        "workspace_id": WORKSPACE_ID,
                        "project_id": PROJECT_ID,
                        "inherited": false,
                        "policy": {
                            "require_verified_tree_before_push": true,
                            "required_command_families": ["cargo test"],
                            "receipt_ttl_secs": 3600,
                        },
                    }})
                } else if path.contains("/receipts/check") {
                    std::thread::sleep(receipt_delay);
                    json!({"success": true, "data": {
                        "allowed": false,
                        "gate": "push",
                        "gate_enabled": true,
                        "target_tree": "0123456789abcdef0123456789abcdef01234567",
                        "ttl_secs": 3600,
                        "missing_command_families": ["cargo test"],
                    }})
                } else {
                    json!({ "data": {} })
                }
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    Api {
        url,
        delivered,
        stop,
    }
}

fn session_key() -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(SESSION.as_bytes()))
}

/// A home whose session has not called `init` (the init gate blocks an MCP
/// call and reports a compliance event), with a folder to work in that is
/// a committed checkout bound to the workspace.
struct Home {
    _temp: tempfile::TempDir,
    home: PathBuf,
    cwd: PathBuf,
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

impl Home {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let cwd = home.join("work");
        std::fs::create_dir_all(cwd.join(".contextstream")).unwrap();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".contextstream")).unwrap();
        std::fs::write(home.join(".claude/settings.json"), "{}").unwrap();
        std::fs::write(
            home.join(".contextstream/session-init-state.json"),
            json!({ "sessions": { session_key(): {
                "require_init": true,
                "context_tip_shown": false,
                "updated_at": chrono::Utc::now().to_rfc3339(),
            } } })
            .to_string(),
        )
        .unwrap();
        git(&cwd, &["init", "-q"]);
        std::fs::write(cwd.join("lib.rs"), "pub fn ready() {}\n").unwrap();
        git(&cwd, &["add", "lib.rs"]);
        git(&cwd, &["commit", "-qm", "init"]);
        std::fs::write(
            cwd.join(".contextstream/config.json"),
            json!({ "workspace_id": WORKSPACE_ID, "project_id": PROJECT_ID }).to_string(),
        )
        .unwrap();
        Self {
            _temp: temp,
            home,
            cwd,
        }
    }

    /// Make `relative` (under the home) a FIFO served from `from` on.
    fn late(&self, relative: &str, from: Instant, stop: Arc<AtomicBool>) {
        let path = self.home.join(relative);
        let content = std::fs::read_to_string(&path).unwrap_or_else(|_| "{}".to_string());
        let _ = std::fs::remove_file(&path);
        let fifo = std::ffi::CString::new(path.to_string_lossy().into_owned()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        std::thread::spawn(move || {
            std::thread::sleep(from.saturating_duration_since(Instant::now()));
            while !stop.load(Ordering::SeqCst) {
                // SAFETY: a valid path; a writer with no reader gets ENXIO.
                let fd = unsafe { libc::open(fifo.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK) };
                if fd < 0 {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                // SAFETY: fd is open for writing.
                unsafe {
                    libc::write(fd, content.as_ptr().cast(), content.len());
                    libc::close(fd);
                }
                // A reader still reading this copy must see its EOF before
                // the next writer opens, or it reads the content twice.
                std::thread::sleep(Duration::from_millis(40));
            }
        });
    }

    /// A `PATH` whose `git status` takes `delay`.
    fn slow_git_path(&self, delay: Duration) -> String {
        let real = Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
        let dir = self.home.join("slow-git");
        std::fs::create_dir_all(&dir).unwrap();
        let wrapper = dir.join("git");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ncase \" $* \" in *\" status \"*) sleep {:.3} ;; esac\nexec '{real}' \"$@\"\n",
                delay.as_secs_f64()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        format!(
            "{}:{}",
            dir.display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }
}

fn mcp_call(cwd: &Path) -> Value {
    json!({
        "session_id": SESSION,
        "hook_event_name": "PreToolUse",
        "cwd": cwd,
        "tool_name": "mcp__github__list_issues",
        "tool_input": { "repo": "acme/api" },
    })
}

fn push_call(cwd: &Path) -> Value {
    json!({
        "session_id": SESSION,
        "hook_event_name": "PreToolUse",
        "cwd": cwd,
        "tool_name": "Bash",
        "tool_input": { "command": "git push origin main" },
    })
}

#[derive(Clone, Default)]
struct HowToRun {
    /// Started through `sh -c '<hook>; :'`, as an editor starts a hook's
    /// command (the shell forks the hook).
    via_shell: bool,
    /// The hook in a process group of its own, as an editor that kills the
    /// group after the hook.
    own_group: bool,
    /// The hook pinned to these CPUs.
    pin: Option<Vec<usize>>,
    /// The program to run; the built binary when `None`.
    exe: Option<PathBuf>,
    /// Removed once the hook started (a sender it cannot start).
    remove_exe_after_start: bool,
    env: Vec<(String, String)>,
}

/// One run as the editor sees it: all from the start of the spawn.
#[derive(Debug)]
struct Ran {
    pid: u32,
    stdout: String,
    answered: Option<Duration>,
    stdout_eof: Duration,
    stderr_eof: Duration,
    exited: Duration,
    exit: Option<i32>,
    /// The inodes of the editor's three pipes.
    pipes: [u64; 3],
    /// When the hook's deadline thread was first seen: how long the hook
    /// took to reach its deadline (`None`: never seen).
    deadline_thread: Option<Duration>,
}

impl Ran {
    fn decision(&self) -> String {
        let answer: Value = serde_json::from_str(self.stdout.trim()).unwrap_or(Value::Null);
        let decision = answer["hookSpecificOutput"]["permissionDecision"]
            .as_str()
            .unwrap_or(if self.stdout.trim().is_empty() {
                "nothing"
            } else {
                "allow"
            })
            .to_string();
        let reason = answer["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap_or_default();
        if reason.contains("could not check") {
            format!("{decision}:could-not-check")
        } else if reason.contains("Verification gate blocked") {
            format!("{decision}:gate")
        } else {
            decision
        }
    }

    /// The latest of EOF on stdout, EOF on stderr and the exit.
    fn done(&self) -> Duration {
        self.stdout_eof.max(self.stderr_eof).max(self.exited)
    }
}

fn inode(fd: i32) -> u64 {
    // SAFETY: an all-zero stat is a valid buffer for fstat to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open for the call; stat is a valid buffer.
    unsafe { libc::fstat(fd, &mut stat) };
    stat.st_ino
}

fn cpu_set(cpus: &[usize]) -> libc::cpu_set_t {
    // SAFETY: an all-zero cpu_set_t is the empty set.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for &cpu in cpus {
        // SAFETY: cpu is below CPU_SETSIZE.
        unsafe { libc::CPU_SET(cpu, &mut set) };
    }
    set
}

/// The CPUs this process may run on.
fn allowed_cpus() -> Vec<usize> {
    // SAFETY: an all-zero cpu_set_t is a valid buffer.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: set is a valid buffer of the size given.
    unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
    (0..libc::CPU_SETSIZE as usize)
        // SAFETY: cpu is below CPU_SETSIZE.
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) })
        .collect()
}

/// `count` threads that spin on `cpus` until `stop`.
fn busy_loops(cpus: &[usize], count: usize, stop: Arc<AtomicBool>) {
    for seed in 0..count {
        let set = cpu_set(cpus);
        let stop = stop.clone();
        std::thread::spawn(move || {
            // SAFETY: set is a valid cpu_set_t; 0 is this thread.
            unsafe { libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) };
            let mut x = seed as u64;
            while !stop.load(Ordering::Relaxed) {
                x = std::hint::black_box(x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1));
            }
        });
    }
}

fn run(home: &Home, api: &str, input: &Value, how: &HowToRun) -> Ran {
    let exe = how
        .exe
        .clone()
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_contextstream-mcp")));
    let mut command = if how.via_shell {
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            &format!(
                "'{}' hook pre-tool-use --contextstream-managed-hook=v1; :",
                exe.display()
            ),
        ]);
        command
    } else {
        let mut command = Command::new(&exe);
        command.args(["hook", "pre-tool-use", "--contextstream-managed-hook=v1"]);
        command
    };
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home.home)
        .env("CLAUDE_CONFIG_DIR", home.home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.home.join(".config"))
        .env("CONTEXTSTREAM_WATCH", "0")
        .env("CONTEXTSTREAM_API_URL", api)
        .env("CONTEXTSTREAM_API_KEY", API_KEY)
        .env("CONTEXTSTREAM_WORKSPACE_ID", WORKSPACE_ID)
        .env("CONTEXTSTREAM_CLIENT", "claude")
        .current_dir(&home.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in &how.env {
        command.env(key, value);
    }
    if how.own_group {
        command.process_group(0);
    }
    if let Some(cpus) = &how.pin {
        let set = cpu_set(cpus);
        // SAFETY: sched_setaffinity is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
                Ok(())
            });
        }
    }
    let started = Instant::now();
    let mut child = command.spawn().unwrap();
    if how.remove_exe_after_start {
        std::fs::remove_file(&exe).unwrap();
    }
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let pipes = [
        inode(stdin.as_raw_fd()),
        inode(stdout.as_raw_fd()),
        inode(stderr.as_raw_fd()),
    ];
    stdin.write_all(input.to_string().as_bytes()).unwrap();
    drop(stdin);
    let read = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut answered = None;
            let mut chunk = [0u8; 4096];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => return (bytes, answered, started.elapsed()),
                    Ok(n) => {
                        bytes.extend_from_slice(&chunk[..n]);
                        if answered.is_none() && bytes.contains(&b'\n') {
                            answered = Some(started.elapsed());
                        }
                    }
                }
            }
        })
    };
    let out = read(Box::new(stdout));
    let err = read(Box::new(stderr));
    let watching = Arc::new(AtomicBool::new(true));
    let watcher = {
        let (pid, watching) = (child.id(), watching.clone());
        std::thread::spawn(move || {
            while watching.load(Ordering::SeqCst) {
                let mut pids = vec![pid];
                if let Ok(children) =
                    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
                {
                    pids.extend(
                        children
                            .split_whitespace()
                            .filter_map(|c| c.parse::<u32>().ok()),
                    );
                }
                for process in pids {
                    for task in std::fs::read_dir(format!("/proc/{process}/task"))
                        .into_iter()
                        .flatten()
                        .flatten()
                    {
                        let comm =
                            std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
                        if comm.starts_with("contextstream-h") {
                            return Some(started.elapsed());
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            None
        })
    };
    let (exit, exited) = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break (status.code(), started.elapsed());
        }
        if started.elapsed() > Duration::from_secs(12) {
            let _ = child.kill();
            let _ = child.wait();
            break (None, started.elapsed());
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    watching.store(false, Ordering::SeqCst);
    let deadline_thread = watcher.join().unwrap();
    let (bytes, answered, stdout_eof) = out.join().unwrap();
    let (_, _, stderr_eof) = err.join().unwrap();
    Ran {
        pid: child.id(),
        stdout: String::from_utf8_lossy(&bytes).into_owned(),
        answered,
        stdout_eof,
        stderr_eof,
        exited,
        exit,
        pipes,
        deadline_thread,
    }
}

/// A live process: its command line, parent, group, session, and where its
/// descriptors point.
#[derive(Debug)]
struct Seen {
    pid: u32,
    cmdline: String,
    ppid: String,
    pgrp: String,
    session: String,
    fds: Vec<(String, String)>,
    /// Its proportional and private memory (`smaps_rollup`).
    pss_kb: u64,
    private_kb: u64,
}

/// The live senders (`hook compliance-send`) started under `tag`.
fn senders(tag: &str) -> Vec<Seen> {
    let needle = format!("{TAG_ENV}={tag}");
    let mut seen = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if !cmdline
            .windows(b"compliance-send".len())
            .any(|window| window == b"compliance-send")
        {
            continue;
        }
        let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
            continue;
        };
        if !environ
            .split(|byte| *byte == 0)
            .any(|pair| pair == needle.as_bytes())
        {
            continue;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let fields: Vec<String> = stat
            .rfind(')')
            .map(|at| {
                stat[at + 1..]
                    .split_whitespace()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let field = |index: usize| fields.get(index).cloned().unwrap_or_default();
        let mut fds = Vec::new();
        for fd in std::fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let target = std::fs::read_link(fd.path())
                .map(|target| target.to_string_lossy().into_owned())
                .unwrap_or_default();
            fds.push((fd.file_name().to_string_lossy().into_owned(), target));
        }
        fds.sort_by_key(|(fd, _)| fd.parse::<u32>().unwrap_or(u32::MAX));
        let rollup =
            std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).unwrap_or_default();
        let kb = |names: &[&str]| -> u64 {
            rollup
                .lines()
                .filter_map(|line| {
                    let (name, rest) = line.split_once(':')?;
                    names
                        .contains(&name.trim())
                        .then(|| rest.split_whitespace().next()?.parse::<u64>().ok())?
                })
                .sum()
        };
        seen.push(Seen {
            pid,
            cmdline: String::from_utf8_lossy(&cmdline).replace('\0', " "),
            ppid: field(1),
            pgrp: field(2),
            session: field(3),
            fds,
            pss_kb: kb(&["Pss"]),
            private_kb: kb(&["Private_Clean", "Private_Dirty"]),
        });
    }
    seen
}

fn ms(duration: Duration) -> u128 {
    duration.as_millis()
}

/// The sender holds none of the editor's pipes, is in a group of its own,
/// carries no event or key on its command line, and its event arrives when
/// the hook's process group is killed right after the answer.
#[test]
#[ignore = "a measurement: run with --ignored --nocapture --test-threads=1"]
fn zz_pipes_the_detached_sender() {
    raise_descriptor_limit();
    for via_shell in [false, true] {
        for round in 0..4 {
            let home = Home::new();
            let api = api(Events::After(Duration::from_secs(2)), Duration::ZERO);
            let tag = format!("sender-{via_shell}-{round}-{}", std::process::id());
            let how = HowToRun {
                via_shell,
                own_group: true,
                env: vec![(TAG_ENV.to_string(), tag.clone())],
                ..HowToRun::default()
            };
            let ran = run(&home, &api.url, &mcp_call(&home.cwd), &how);
            // The editor kills the hook's group once it has the answer.
            // SAFETY: a negative pid names the process group.
            let killed = unsafe { libc::kill(-(ran.pid as i32), libc::SIGKILL) };
            let found = {
                let until = Instant::now() + Duration::from_millis(1_500);
                loop {
                    let seen = senders(&tag);
                    if !seen.is_empty() || Instant::now() > until {
                        break seen;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            let until = Instant::now() + Duration::from_secs(4);
            while api.delivered.lock().unwrap().is_empty() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            let delivered = api.delivered.lock().unwrap().clone();
            for sender in &found {
                let editor_pipes: Vec<&(String, String)> = sender
                    .fds
                    .iter()
                    .filter(|(_, target)| {
                        ran.pipes
                            .iter()
                            .any(|inode| target == &format!("pipe:[{inode}]"))
                    })
                    .collect();
                println!(
                    "PIPES|sender|shell={via_shell}|round={round}|pid {}|cmdline={:?}|key on cmdline={}|ppid={} pgrp={} session={} hook pid/group={}|fds={:?}|editor pipes held={:?}",
                    sender.pid,
                    sender.cmdline,
                    sender.cmdline.contains(API_KEY) || sender.cmdline.contains("rule_key"),
                    sender.ppid,
                    sender.pgrp,
                    sender.session,
                    ran.pid,
                    sender.fds,
                    editor_pipes
                );
            }
            println!(
                "PIPES|run|shell={via_shell}|round={round}|{}|exit {:?}|answer {:?}ms|stdout EOF {}ms|stderr EOF {}ms|exit {}ms|group kill {}|senders seen {}|events delivered {} with keys {:?}",
                ran.decision(),
                ran.exit,
                ran.answered.map(ms),
                ms(ran.stdout_eof),
                ms(ran.stderr_eof),
                ms(ran.exited),
                if killed == 0 { "hit a live group" } else { "found no group (hook gone)" },
                found.len(),
                delivered.len(),
                delivered
            );
        }
    }
}

/// The hook's binary is removed once the hook started, so the sender cannot
/// be started: the answer, its exit status and its timing are those of a
/// run whose sender starts.
#[test]
#[ignore = "a measurement: run with --ignored --nocapture --test-threads=1"]
fn zz_pipes_a_sender_that_cannot_start() {
    raise_descriptor_limit();
    for round in 0..3 {
        for removed in [false, true] {
            let home = Home::new();
            let api = api(Events::After(Duration::ZERO), Duration::ZERO);
            let copy = home.home.join("bin-copy");
            std::fs::copy(env!("CARGO_BIN_EXE_contextstream-mcp"), &copy).unwrap();
            let how = HowToRun {
                exe: Some(copy),
                remove_exe_after_start: removed,
                ..HowToRun::default()
            };
            let ran = run(&home, &api.url, &mcp_call(&home.cwd), &how);
            std::thread::sleep(Duration::from_millis(700));
            println!(
                "PIPES|no-sender|round={round}|binary removed={removed}|{}|exit {:?}|answer {:?}ms|done {}ms|events delivered {}|answer line {:?}",
                ran.decision(),
                ran.exit,
                ran.answered.map(ms),
                ms(ran.done()),
                api.delivered.lock().unwrap().len(),
                ran.stdout.trim().chars().take(120).collect::<String>()
            );
        }
    }
}

/// Tool calls at `rate` a second for `seconds`, each reporting an event to
/// an API that never answers one: how many senders are alive at once.
#[test]
#[ignore = "a measurement: run with --ignored --nocapture --test-threads=1"]
fn zz_pipes_a_storm_of_tool_calls() {
    raise_descriptor_limit();
    for (rate, seconds) in [(10u64, 6u64), (100, 3)] {
        let api = Arc::new(api(Events::Never, Duration::ZERO));
        let tag = format!("storm-{rate}-{}", std::process::id());
        let homes: Vec<Arc<Home>> = (0..8).map(|_| Arc::new(Home::new())).collect();
        let started = Instant::now();
        let total = rate * seconds;
        let worst_done = Arc::new(Mutex::new(Duration::ZERO));
        let finished = Arc::new(AtomicUsize::new(0));
        for index in 0..total {
            let at = started + Duration::from_millis(index * 1_000 / rate);
            let (api, tag, worst_done, finished) = (
                api.clone(),
                tag.clone(),
                worst_done.clone(),
                finished.clone(),
            );
            let home = homes[index as usize % homes.len()].clone();
            std::thread::spawn(move || {
                std::thread::sleep(at.saturating_duration_since(Instant::now()));
                let how = HowToRun {
                    env: vec![(TAG_ENV.to_string(), tag)],
                    ..HowToRun::default()
                };
                let ran = run(&home, &api.url, &mcp_call(&home.cwd), &how);
                let mut worst = worst_done.lock().unwrap();
                *worst = (*worst).max(ran.done());
                finished.fetch_add(1, Ordering::SeqCst);
            });
        }
        let mut peak = (0usize, Duration::ZERO, 0u64, 0u64);
        let mut last_alive = Duration::ZERO;
        while started.elapsed() < Duration::from_secs(seconds + 12) {
            let seen = senders(&tag);
            if seen.len() > peak.0 {
                let pss: u64 = seen.iter().map(|sender| sender.pss_kb).sum();
                let private: u64 = seen.iter().map(|sender| sender.private_kb).sum();
                peak = (seen.len(), started.elapsed(), pss, private);
            }
            if !seen.is_empty() {
                last_alive = started.elapsed();
            }
            if finished.load(Ordering::SeqCst) as u64 == total
                && seen.is_empty()
                && started.elapsed() > Duration::from_secs(seconds)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        println!(
            "PIPES|storm|{rate} calls/s for {seconds}s ({total} calls)|hooks finished {}|worst hook done {}ms|peak senders alive {} at {}ms (PSS {} MB, private {} MB in all)|last sender seen at {}ms|events that reached the API {}",
            finished.load(Ordering::SeqCst),
            ms(*worst_done.lock().unwrap()),
            peak.0,
            ms(peak.1),
            peak.2 / 1024,
            peak.3 / 1024,
            ms(last_alive),
            api.delivered.lock().unwrap().len()
        );
    }
}

/// A case of [`zz_pipes_the_latest_end_under_load`]: what the hook is
/// given, and what holds it.
#[derive(Clone, Copy, Debug)]
enum Case {
    /// The session's init state is never readable in time: the deadline
    /// holds its answer to the limit and prints "could not check".
    HeldToTheLimit,
    /// The init state answers 4.45 s after the start, just before the hold
    /// ends: the hook answers itself, late.
    DecidedJustBeforeTheLimit,
    /// A push whose gate reads slowly (`git status` 1.2 s, twice) and whose
    /// receipt check is answered 2 s later: the gate's API limit passes,
    /// and the hook's own thread prints "could not check" and ends its
    /// process itself.
    GateApiPastTheLimit,
    /// An ordinary Read: nothing holds it.
    Ordinary,
}

/// Many hooks at once on two CPUs beside busy loops: the latest of the
/// answer, EOF on stdout and stderr, and the exit.
#[test]
#[ignore = "a measurement: run with --ignored --nocapture --test-threads=1"]
fn zz_pipes_the_latest_end_under_load() {
    raise_descriptor_limit();
    let cpus = allowed_cpus();
    let pinned: Vec<usize> = cpus.iter().rev().take(2).copied().collect();
    let rounds: usize = std::env::var("PIPES_ROUNDS")
        .ok()
        .and_then(|rounds| rounds.parse().ok())
        .unwrap_or(3);
    println!(
        "PIPES|load|cpus allowed {}|pinned to {pinned:?}",
        cpus.len()
    );
    for (busy, at_once, via_shell) in [
        (0usize, 1usize, true),
        (2, 4, true),
        (4, 8, true),
        (4, 16, true),
        (8, 24, true),
        (8, 24, false),
    ] {
        let stop = Arc::new(AtomicBool::new(false));
        busy_loops(&pinned, busy, stop.clone());
        for case in [
            Case::HeldToTheLimit,
            Case::DecidedJustBeforeTheLimit,
            Case::GateApiPastTheLimit,
            Case::Ordinary,
        ] {
            let mut worst: Option<(Duration, String)> = None;
            let mut outcomes = std::collections::BTreeMap::<String, usize>::new();
            let mut over = 0;
            let mut past_five = 0;
            let mut latest_deadline_thread = Duration::ZERO;
            let mut runs = 0;
            for _ in 0..rounds {
                let threads: Vec<_> = (0..at_once)
                    .map(|_| {
                        let pinned = pinned.clone();
                        std::thread::spawn(move || {
                            let home = Home::new();
                            let stop = Arc::new(AtomicBool::new(false));
                            let mut env = Vec::new();
                            let (api, input) = match case {
                                Case::HeldToTheLimit | Case::DecidedJustBeforeTheLimit => (
                                    api(Events::After(Duration::ZERO), Duration::ZERO),
                                    mcp_call(&home.cwd),
                                ),
                                Case::GateApiPastTheLimit => {
                                    env.push((
                                        "PATH".to_string(),
                                        home.slow_git_path(Duration::from_millis(1_200)),
                                    ));
                                    (
                                        api(Events::After(Duration::ZERO), Duration::from_secs(2)),
                                        push_call(&home.cwd),
                                    )
                                }
                                Case::Ordinary => (
                                    api(Events::After(Duration::ZERO), Duration::ZERO),
                                    json!({
                                        "session_id": SESSION,
                                        "hook_event_name": "PreToolUse",
                                        "cwd": home.cwd,
                                        "tool_name": "Read",
                                        "tool_input": { "file_path": home.cwd.join("lib.rs") },
                                    }),
                                ),
                            };
                            let how = HowToRun {
                                via_shell,
                                pin: Some(pinned),
                                env,
                                ..HowToRun::default()
                            };
                            let from = Instant::now();
                            match case {
                                Case::HeldToTheLimit => home.late(
                                    ".contextstream/session-init-state.json",
                                    from + Duration::from_secs(9),
                                    stop.clone(),
                                ),
                                Case::DecidedJustBeforeTheLimit => home.late(
                                    ".contextstream/session-init-state.json",
                                    from + Duration::from_millis(4_450),
                                    stop.clone(),
                                ),
                                _ => {}
                            }
                            let ran = run(&home, &api.url, &input, &how);
                            stop.store(true, Ordering::SeqCst);
                            ran
                        })
                    })
                    .collect();
                for thread in threads {
                    let ran = thread.join().unwrap();
                    runs += 1;
                    *outcomes.entry(ran.decision()).or_default() += 1;
                    if ran.done() >= Duration::from_millis(4_700) {
                        over += 1;
                    }
                    if ran.done() >= Duration::from_secs(5) {
                        past_five += 1;
                    }
                    latest_deadline_thread =
                        latest_deadline_thread.max(ran.deadline_thread.unwrap_or_default());
                    let line = format!(
                        "{}|deadline thread seen {:?}ms|exit {:?}|answer {:?}ms|stdout EOF {}ms|stderr EOF {}ms|exit {}ms",
                        ran.decision(),
                        ran.deadline_thread.map(ms),
                        ran.exit,
                        ran.answered.map(ms),
                        ms(ran.stdout_eof),
                        ms(ran.stderr_eof),
                        ms(ran.exited)
                    );
                    if worst.as_ref().is_none_or(|(worst, _)| ran.done() > *worst) {
                        worst = Some((ran.done(), line));
                    }
                }
            }
            if let Some((done, line)) = worst {
                println!(
                    "PIPES|load|busy {busy} on 2 CPUs|{at_once} hooks at once|shell={via_shell}|{case:?}|{runs} runs|outcomes {outcomes:?}|done at or past 4.7 s: {over}, at or past 5 s: {past_five}|latest deadline thread {}ms|worst done {}ms (margin to 5 s: {}ms)|{line}",
                    ms(latest_deadline_thread),
                    ms(done),
                    5_000i128 - ms(done) as i128
                );
            }
        }
        stop.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
    }
}
