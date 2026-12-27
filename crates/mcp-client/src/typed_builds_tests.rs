use super::*;
use std::process::Command as Std;

const SECOND: Duration = Duration::from_secs(1);

fn git_ok(dir: &Path, args: &[&str]) {
    let out = Std::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {said}");
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// A project with a suite: its sources, a spec, a page object that loads the
/// runner, a helper that does not, and an ignored build.
fn project() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git_ok(dir, &["init", "-q"]);
    write(dir, ".gitignore", "dist/\n.env\n");
    write(dir, "web/src/main.ts", "export const one = 1;\n");
    write(dir, "web/playwright.config.ts", "export default {};\n");
    write(
        dir,
        "web/e2e/page.ts",
        "import { test } from '@playwright/test';\n",
    );
    write(dir, "web/e2e/data.ts", "export const shown = 'one';\n");
    write(dir, "web/e2e/shop.spec.ts", "// a spec\n");
    write(dir, "api/src/lib.ts", "export {};\n");
    git_ok(dir, &["add", "-A"]);
    git_ok(dir, &["commit", "-q", "-m", "first"]);
    temp
}

fn typed(line: &str, cwd: &Path) -> Vec<(String, String)> {
    let found = builds_in(line, None, cwd, &[]);
    found
        .into_iter()
        .map(|build| {
            let folder = build.folder.strip_prefix(cwd).unwrap_or(&build.folder);
            (build.line, folder.display().to_string())
        })
        .collect()
}

fn is_a_build(line: &str) -> bool {
    !typed(line, Path::new("/p")).is_empty()
}

#[test]
fn a_build_is_known_however_it_is_typed() {
    for line in [
        "npm run build",
        "npm run build:e2e",
        "npm run build -- --mode e2e",
        "npm run-script build",
        "npm --prefix web run build",
        "npm run build -w web",
        "pnpm build",
        "pnpm build:e2e",
        "pnpm -C desktop build:e2e",
        "pnpm --dir desktop run build",
        "pnpm --filter @scope/web run build:prod",
        "pnpm -r build",
        "pnpm -w build",
        "corepack pnpm build",
        "yarn build",
        "yarn run build",
        "yarn workspace web build",
        "bun run build",
        "bun build ./src/index.ts --outdir dist",
        "npm run e2e:build",
        "npm run test:e2e:build",
        "npm run generate",
        "npm run db:codegen",
        "npx vite build",
        "npx --yes vite@5 build --mode e2e",
        "npx -p vite vite build",
        "npx next build",
        "npx next typegen",
        "npx svelte-kit sync",
        "npx storybook build -o out",
        "npx remix vite:build",
        "npx some-tool codegen",
        "npx @angular/cli build",
        "npx tsup",
        "npx tsc",
        "npx tsc -p tsconfig.build.json",
        "npx tsc --noEmit false",
        "npx rollup -c rollup.config.js",
        "npx prisma generate",
        "npx turbo run build --filter web",
        "npx turbo build",
        "npx nx run web:build",
        "npx nx build web",
        "pnpm exec tsc -b",
        "pnpm exec vite build",
        "yarn exec vite build",
        "./node_modules/.bin/vite build",
        "vite build",
        "tsc -b",
        "NODE_ENV=production npx vite build",
        "timeout 300 npm run build",
        "npm run build > build.log 2>&1",
        "npm run build 2>&1 | tail -5",
        "NEXT_PUBLIC_POSTHOG_KEY=any npm run build",
        "VITE_API_KEY=x VITE_TOKEN=y npm run build",
    ] {
        assert!(is_a_build(line), "{line}");
    }
}

#[test]
fn what_checks_serves_or_only_looks_is_no_build() {
    for line in [
        "npm test",
        "npm run test",
        "npm run test:export",
        "npm run lint",
        "npm run typecheck:build",
        "npm run check:build",
        "npm run lint:export",
        "npm run dev",
        "npm run start",
        "npm run preview",
        "npm run serve:build",
        "npm run watch:build",
        "npm run build -- --watch",
        "npm ci",
        "npm install",
        "npm rebuild",
        "npm",
        "yarn",
        "pnpm install",
        "pnpm",
        "pnpm run",
        "yarn workspace",
        "yarn workspace web",
        "corepack",
        "corepack pnpm",
        "npx",
        "npx --yes",
        "npx -p",
        "npm --prefix",
        "npm --prefix web",
        "bun test",
        "bun install",
        "npx tsc --noEmit",
        "npx tsc -p . --noemit",
        "npx tsc -w",
        "npx tsc --watch",
        "npx tsc --version",
        "npx tsc -v",
        "npx tsc --init",
        "npx webpack serve",
        "npx vite",
        "npx vite preview",
        "npx vite build --watch",
        "npx vite build --help",
        "npx turbo run test",
        "npx turbo",
        "npx nx test web",
        "npx playwright test",
        "npx vitest run build",
        "npx eslint build",
        "go build ./...",
        "cargo build",
        "docker build .",
        "docker compose build",
        "make build",
        "python3 -m build",
        "node scripts/build.mjs",
        "./scripts/build.sh",
        "bash scripts/build.sh",
        "export build",
        "git commit -m build",
        "echo npm run build",
        "echo build $?",
        "ls build",
        "rm -rf build",
        "mkdir build",
        "cat build",
        "rclone sync build box:site",
        "uv sync",
        "terraform export",
    ] {
        assert!(!is_a_build(line), "{line}");
    }
}

#[test]
fn a_line_that_tells_a_secret_is_not_kept() {
    for line in [
        "API_KEY=abc npm run build",
        "SENTRY_AUTH_TOKEN=abc npx next build",
        "DB_PASSWORD=x NODE_ENV=production npm run build",
        "DATABASE_URL=postgres://me:pass@host/db npm run build",
        "env STRIPE_SECRET=x npm run build",
        "FOO=\"a API_KEY=b\" npm run build",
        "npm run build -- --auth-token=abc",
        "npm run build -- --api-key abc",
        "CONTEXTSTREAM_X=1 npm run build",
        // The prefix alone makes nothing public.
        "MY_VITE_KEY=abc npm run build",
    ] {
        assert!(!is_a_build(line), "{line}");
    }
    // Others of the same line are.
    let kept = typed("TOKEN=x npm run generate && npm run build", Path::new("/p"));
    assert_eq!(kept, [("npm run build".to_owned(), String::new())]);
    // An address without a login is none.
    assert!(is_a_build("BASE_URL=http://localhost:3000/a npm run build"));
}

#[test]
fn the_builds_of_a_line_are_told_with_their_folders() {
    let cwd = Path::new("/p");
    let is = |line: &str, expected: &[(&str, &str)]| {
        let expected: Vec<_> = expected
            .iter()
            .map(|(line, folder)| ((*line).to_owned(), (*folder).to_owned()))
            .collect();
        assert_eq!(typed(line, cwd), expected, "{line}");
    };
    is(
        "pnpm build:e2e >/dev/null 2>&1; echo build $?; pnpm exec playwright test | tail",
        &[("pnpm build:e2e", "")],
    );
    is(
        "cd web && npm run generate && npm run build && npx playwright test",
        &[("npm run generate", "web"), ("npm run build", "web")],
    );
    is(
        "(cd web && npm run build); npm run build",
        &[("npm run build", "web"), ("npm run build", "")],
    );
    is(
        "cd web && cd ui && CI=1   npm  run   build",
        &[("CI=1 npm run build", "web/ui")],
    );
    is(
        "cd /other/place && npm run build",
        &[("npm run build", "/other/place")],
    );
    is("bash -lc 'npm run build'", &[("npm run build", "")]);
    // Only the shell knows where these ran, or that they ran here at all.
    for line in [
        "cd $WEB && npm run build",
        "cd ~/web && npm run build",
        "cd \"my web\" && npm run build",
        "cd - && npm run build",
        "cd && npm run build",
        "cd w* && npm run build",
        "pushd web; npm run build; popd",
        "ssh box 'npm run build'",
        "npm run build 'unfinished",
    ] {
        is(line, &[]);
    }
    let long = format!("npm run build -- {}", "x".repeat(MAX_LINE_LEN));
    is(&long, &[]);
    is("npm run build -- 'a\nb'", &[]);
}

#[test]
fn how_a_build_ended_is_told_where_the_line_says_it() {
    let ok = |line: &str, ok| builds_in(line, ok, Path::new("/p"), &[])[0].ok;
    assert_eq!(ok("npm run build", Some(true)), Some(true));
    assert_eq!(ok("npm run build", Some(false)), Some(false));
    assert_eq!(ok("npm run build && npm test", Some(true)), Some(true));
    assert_eq!(ok("npm run build && npm test", Some(false)), None);
    assert_eq!(ok("npm run build; npm test", Some(true)), None);
    assert_eq!(ok("npm run build | tail", Some(true)), None);
}

#[test]
fn a_local_queue_wrapper_is_read_past() {
    let wrappers = ["queue-slot".to_owned()];
    let read = |line: &str, wrappers: &[String]| builds_in(line, None, Path::new("/p"), wrappers);
    for (line, expected) in [
        ("queue-slot npm run build", "npm run build"),
        ("CI=1 queue-slot npm run build", "CI=1 npm run build"),
        ("/opt/bin/queue-slot npx vite build", "npx vite build"),
        (
            "queue-slot ./node_modules/.bin/vite build",
            "./node_modules/.bin/vite build",
        ),
    ] {
        let found = read(line, &wrappers);
        assert_eq!(found.len(), 1, "{line}");
        assert_eq!(found[0].line, expected);
        assert!(read(line, &[]).is_empty(), "{line}");
    }
    assert!(read("queue-slot", &wrappers).is_empty());
}

#[test]
fn a_check_has_one_name_however_it_is_typed() {
    let project = project();
    let root = project.path();
    let name = |line: &str| Case::of(line, root).map(|case| case.name);
    let same = |name_of: &str, lines: &[&str]| {
        for line in lines {
            assert_eq!(name(line).as_deref(), Some(name_of), "{line}");
        }
    };
    same(
        "web\nplaywright test",
        &[
            "cd web && npx playwright test",
            "cd web && pnpm exec playwright test --project=smoke e2e/shop.spec.ts",
            "cd web && ./node_modules/.bin/playwright test -g \"a b\" 2>&1 | tail -40",
            "pnpm --dir web exec playwright test",
            "npx --prefix web playwright test",
            "cd web && CI=1 timeout 300 yarn exec playwright test",
        ],
    );
    same(
        "web\nrun test:e2e",
        &[
            "cd web && npm run test:e2e",
            "cd web && pnpm test:e2e -- --workers 2",
            "npm --prefix web run test:e2e",
            "npm run test:e2e --prefix web",
        ],
    );
    same("\nrun test", &["npm test", "pnpm t", "yarn test a.test.ts"]);
    same("\nbun test", &["bun test"]);
    same("\n[web] run test", &["pnpm --filter web test"]);
    same(
        "\nplaywright test --config web/playwright.config.ts",
        &[
            "npx playwright test --config web/playwright.config.ts",
            "npx playwright test -c web/playwright.config.ts --workers 2",
            "npx playwright test --config=web/playwright.config.ts",
        ],
    );
    same("\nnode web/check.mjs", &["node web/check.mjs --all"]);
    same(
        "\ntsc && vitest run",
        &["npx tsc --noEmit && npx vitest run a.test.ts | tail -5"],
    );
    // One that makes its build itself, or can't be read, has none.
    for line in [
        "npm run build && npx playwright test",
        "cd web && npx vite build && npx playwright test",
        "npx playwright test 'unfinished",
        "cd $WEB && npx playwright test",
        "cd nowhere && npx playwright test",
        "echo nothing",
        "npm",
        "",
    ] {
        assert_eq!(name(line), None, "{line}");
    }
    let long = format!("node {}.mjs", "x".repeat(MAX_LINE_LEN));
    assert_eq!(name(&long), None);
}

#[test]
fn checkouts_of_one_repository_share_what_a_check_needs() {
    let project = project();
    let trees = tempfile::tempdir().unwrap();
    let other = trees.path().join("other");
    git_ok(
        project.path(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            &other.to_string_lossy(),
        ],
    );
    let here = Case::of("npx playwright test", &project.path().join("web")).unwrap();
    let there = Case::of("npx playwright test", &other.join("web")).unwrap();
    assert_ne!(here.checkout, there.checkout);
    assert_eq!(
        (&here.repository, &here.name),
        (&there.repository, &there.name)
    );
    let now = SystemTime::now();
    let mut store = Store::default();
    store.learn(&here, Lesson::CameBack(Lack::Said), now);
    assert!(store.want(&there, now).is_some());
    assert!(store.is_wanted_around(&other.join("api"), now));
    assert!(!store.is_wanted_around(trees.path(), now));
    // A build is of the checkout it ran in.
    let build = &builds_in("npm run build", None, &project.path().join("web"), &[])[0];
    store.note(build, "c1", Place::Here, now);
    assert!(store.has_builds(&here) && !store.has_builds(&there));
    assert_eq!(store.builds(&here, "c1", now).len(), 1);
    assert_eq!(store.builds(&there, "c1", now).len(), 0);
}

async fn code(dir: &Path) -> String {
    code_in(dir, Duration::from_secs(30)).await.unwrap()
}

#[tokio::test]
async fn the_code_is_the_same_until_something_a_build_reads_changes() {
    let project = project();
    let dir = project.path();
    let first = code(dir).await;
    assert_eq!(first.len(), 64);
    // Asked from any folder of it.
    assert_eq!(code(&dir.join("web/src")).await, first);
    // What git ignores, and the tests' own files.
    write(dir, "dist/index.html", "built\n");
    write(dir, ".env", "A=1\n");
    write(dir, "web/e2e/shop.spec.ts", "// another spec\n");
    write(dir, "web/e2e/new.spec.ts", "// a new spec\n");
    write(
        dir,
        "web/e2e/page.ts",
        "import { expect } from \"@playwright/test\";\n// more\n",
    );
    write(
        dir,
        "web/e2e/shop.spec.ts-snapshots/a.png",
        "a picture of it\n",
    );
    write(
        dir,
        "web/playwright.config.ts",
        "export default { workers: 2 };\n",
    );
    assert_eq!(code(dir).await, first);
    std::fs::remove_file(dir.join("web/e2e/shop.spec.ts")).unwrap();
    assert_eq!(code(dir).await, first);
    // A commit of all that changes no code.
    git_ok(dir, &["add", "-A"]);
    git_ok(dir, &["commit", "-q", "-m", "tests"]);
    assert_eq!(code(dir).await, first);

    // A helper of the tests that a source could read as well.
    write(dir, "web/e2e/data.ts", "export const shown = 'two';\n");
    let second = code(dir).await;
    assert_ne!(second, first);
    write(dir, "web/e2e/data.ts", "export const shown = 'one';\n");
    assert_eq!(code(dir).await, first);
    // A page object that no longer loads the runner is code like any other.
    write(dir, "web/e2e/page.ts", "export {};\n");
    assert_ne!(code(dir).await, first);
    write(
        dir,
        "web/e2e/page.ts",
        "import { test } from '@playwright/test';\n",
    );
    assert_eq!(code(dir).await, first);
    // Sources: changed, new, gone, and moved.
    write(dir, "web/src/main.ts", "export const one = 2;\n");
    let changed = code(dir).await;
    assert_ne!(changed, first);
    write(dir, "web/src/main.ts", "export const one = 1;\n");
    write(dir, "web/src/new.ts", "");
    let new = code(dir).await;
    assert!(new != first && new != changed);
    std::fs::rename(dir.join("web/src/new.ts"), dir.join("web/src/old.ts")).unwrap();
    assert_ne!(code(dir).await, new);
    std::fs::remove_file(dir.join("web/src/old.ts")).unwrap();
    assert_eq!(code(dir).await, first);
    std::fs::remove_file(dir.join("web/src/main.ts")).unwrap();
    assert_ne!(code(dir).await, first);
}

#[tokio::test]
async fn no_state_is_told_where_there_is_no_checkout_or_no_time() {
    let nowhere = tempfile::tempdir().unwrap();
    assert_eq!(code_in(nowhere.path(), Duration::from_secs(30)).await, None);
    let project = project();
    assert_eq!(code_in(project.path(), Duration::ZERO).await, None);
}

#[test]
fn a_listing_is_read_record_by_record() {
    let record = |mode: &str, id: char, path: &str| format!("{mode} blob {id}\t{path}\0");
    let digest = |records: &[String]| {
        let mut asked = Vec::new();
        let told = code_digest(records.concat().as_bytes(), |path| {
            asked.push(path.to_owned());
            Some(("import '@playwright/test'".to_owned(), 25))
        });
        (told, asked)
    };
    let source = record("100644", 'a', "src/a.ts");
    let (alone, asked) = digest(std::slice::from_ref(&source));
    assert!(asked.is_empty(), "no source is read: {asked:?}");
    let spec = record("100644", 'b', "e2e/a.spec.ts");
    assert_eq!(digest(&[source.clone(), spec]).0, alone);
    let fixture = record("100755", 'c', "e2e/fixtures.ts");
    let (told, asked) = digest(&[source.clone(), fixture]);
    assert_eq!(
        (told, asked),
        (alone.clone(), vec!["e2e/fixtures.ts".into()])
    );
    // A link is no file of the tests, whatever it leads to.
    let link = record("120000", 'd', "e2e/fixtures.ts");
    let (told, asked) = digest(&[source.clone(), link]);
    assert!(told != alone && asked.is_empty());
    // The mode and the place of a file belong to it.
    for other in [
        record("100755", 'a', "src/a.ts"),
        record("100644", 'b', "src/a.ts"),
        record("100644", 'a', "src/b.ts"),
    ] {
        assert_ne!(digest(&[other]).0, alone);
    }
    // More files than are read are told by their ids.
    let many = |id: char| -> Vec<String> {
        (0..MOST_READ + 1)
            .map(|at| record("100644", id, &format!("e2e/f{at:05}.ts")))
            .collect()
    };
    let (first, asked) = digest(&many('a'));
    assert_eq!(asked.len(), MOST_READ);
    assert_eq!(digest(&many('a')).0, first);
    assert_ne!(digest(&many('b')).0, first);
}

#[test]
fn the_tests_own_files_are_known_as_the_service_knows_them() {
    for path in [
        "a.spec.ts",
        "e2e/a.spec.ts",
        "src/a.test.tsx",
        "a.test.mjs",
        "a.spec.cts",
        "e2e/a.spec.ts-snapshots/x/y.png",
        "src/__snapshots__/a.test.ts.snap",
        "playwright.config.ts",
        "web/playwright.ci.config.mjs",
        "playwright-e2e.config.js",
    ] {
        assert!(TEST_FILE.is_match(path), "{path}");
    }
    for path in [
        "src/a.ts",
        "spec.ts",
        "a.spec.rs",
        "a.spec.ts.bak",
        "vite.config.ts",
        "myplaywright.config.ts",
        "a.specs.ts",
    ] {
        assert!(!TEST_FILE.is_match(path), "{path}");
    }
    for path in [
        "e2e/a.ts",
        "web/tests/pages/shop.ts",
        "__tests__/a.js",
        "playwright/fixtures.mts",
        "browser-tests/a.ts",
        "e2e_shared/a.ts",
        "spec/a.jsx",
    ] {
        assert!(TEST_FOLDER.is_match(path), "{path}");
    }
    for path in [
        "src/a.ts",
        "latest/a.ts",
        "e2e/a.json",
        "contest/a.ts",
        "e2e.ts",
    ] {
        assert!(!TEST_FOLDER.is_match(path), "{path}");
    }
    for text in [
        "import { test } from '@playwright/test'",
        "import '@playwright/test';",
        "const { test } = require(\"@playwright/test\")",
        "await import( 'playwright/test' )",
        "export * from \"@playwright/test\"",
    ] {
        assert!(TEST_RUNNER.is_match(text), "{text}");
    }
    for text in [
        "import { chromium } from 'playwright'",
        "// see @playwright/test",
        "import x from '@playwright/test-utils'",
    ] {
        assert!(!TEST_RUNNER.is_match(text), "{text}");
    }
}

#[test]
fn what_a_refusal_says_of_a_lack() {
    let said = "the run reads dist/app.js, which is ignored and not sent";
    for (code, words, expected) in [
        ("web_server_failed", "", Some(Lack::Said)),
        ("suite_lacks", "", Some(Lack::Said)),
        ("ignored_file_needed", said, Some(Lack::Said)),
        ("suite_unproven", "", Some(Lack::Perhaps)),
        ("suite_empty", "", Some(Lack::Perhaps)),
        (
            "ignored_file_needed",
            "the run reads .env.local, which is ignored",
            None,
        ),
        (
            "ignored_file_needed",
            "the run reads web/.env, which is ignored",
            None,
        ),
        ("suite_resting", "", None),
        ("suite_unfinished", "", None),
        ("host_resources", "", None),
        ("run_wrote_tree", "", None),
        ("", "", None),
    ] {
        assert_eq!(lack(code, words), expected, "{code}: {words}");
    }
}

/// A store, a check and the builds of one project, and a clock.
struct Bench {
    project: tempfile::TempDir,
    store: Store,
    case: Case,
    now: SystemTime,
}

impl Bench {
    fn new() -> Self {
        let project = project();
        let case = Case::of("npx playwright test", &project.path().join("web")).unwrap();
        Self {
            project,
            store: Store::default(),
            case,
            now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        }
    }

    fn note(&mut self, line: &str, code: &str, place: Place) {
        self.now += SECOND;
        for build in builds_in(line, None, self.project.path(), &[]) {
            self.store.note(&build, code, place, self.now);
        }
    }

    fn builds(&self, code: &str) -> Vec<Ready> {
        self.store.builds(&self.case, code, self.now)
    }

    /// The builds of `code`, each with where it ran.
    fn known(&self, code: &str) -> Vec<String> {
        shown(&self.builds(code))
    }

    fn want(&self) -> Option<&Want> {
        self.store.want(&self.case, self.now)
    }

    fn learn(&mut self, lesson: Lesson) {
        self.now += SECOND;
        self.store.learn(&self.case, lesson, self.now);
    }

    /// `alone`, `here`, or the builds it begins with.
    fn first(&self, code: &str) -> String {
        self.begins(code, false)
    }

    fn begins(&self, code: &str, only_there: bool) -> String {
        match first(self.want(), &self.builds(code), only_there, self.now) {
            First::Alone => "alone".to_owned(),
            First::Here => "here".to_owned(),
            First::After(builds) => shown(&builds).join(", "),
        }
    }

    fn once_more(&self, lack: Lack, code: &str) -> String {
        shown(&once_more(lack, self.want(), &self.builds(code), self.now)).join(", ")
    }
}

fn shown(builds: &[Ready]) -> Vec<String> {
    builds
        .iter()
        .map(|one| {
            let folder = one.build.folder.file_name().unwrap().to_string_lossy();
            let place = match (one.here, one.there) {
                (true, true) => "both",
                (true, false) => "here",
                (false, true) => "there",
                (false, false) => "nowhere",
            };
            let folder = match ["web", "api"].contains(&&*folder) {
                true => folder.into_owned(),
                false => String::new(),
            };
            format!("{folder}:{} {place}", one.build.line)
        })
        .collect()
}

#[test]
fn builds_are_kept_in_the_order_they_were_typed() {
    let mut bench = Bench::new();
    let (gen, build) = ("cd web && npm run generate", "cd web && npm run build");
    bench.note(gen, "c1", Place::Here);
    bench.note(build, "c1", Place::Here);
    let both = ["web:npm run generate here", "web:npm run build here"];
    assert_eq!(bench.known("c1"), both);
    // Typed again, both or the last one.
    bench.note(build, "c1", Place::Here);
    bench.note(gen, "c1", Place::Here);
    bench.note(build, "c1", Place::Here);
    assert_eq!(bench.known("c1"), both);
    // What was sent keeps its place.
    bench.note(gen, "c1", Place::There);
    assert_eq!(
        bench.known("c1"),
        ["web:npm run generate both", "web:npm run build here"]
    );
    bench.note(build, "c1", Place::There);
    let there = ["web:npm run generate both", "web:npm run build both"];
    assert_eq!(bench.known("c1"), there);
    // It is still there once it was typed here again.
    bench.note(build, "c1", Place::Here);
    assert_eq!(bench.known("c1"), there);
    // Other code: only what was typed for it.
    assert!(bench.known("c2").is_empty());
    bench.note(build, "c2", Place::Here);
    assert_eq!(bench.known("c2"), ["web:npm run build here"]);
    assert_eq!(bench.known("c1"), ["web:npm run generate both"]);
    bench.note("npm run build", "c2", Place::There);
    assert_eq!(
        bench.known("c2"),
        ["web:npm run build here", ":npm run build there"]
    );
    // Back at the older code the build is of the newer.
    assert_eq!(bench.known("c1").len(), 1);
}

#[test]
fn a_build_works_in_the_folder_its_manager_was_told() {
    let mut bench = Bench::new();
    for line in [
        "cd web && npm run build",
        "pnpm --dir web build",
        "npm --prefix ./web run build",
        "cd api && pnpm -C ../web build",
        "npm run build",
        "cd api && npm run build",
        "pnpm -C api build",
    ] {
        bench.note(line, line, Place::Here);
        let near = bench.builds(line)[0].near;
        assert_eq!(near, line.contains("web"), "{line}");
    }
}

#[test]
fn notes_are_bounded_and_grow_old() {
    let mut bench = Bench::new();
    for at in 0..MAX_BUILDS + 3 {
        bench.note(&format!("npm run build:{at}"), "c1", Place::Here);
    }
    let known = bench.known("c1");
    assert_eq!(known.len(), MAX_BUILDS);
    assert_eq!(known[0], ":npm run build:3 here");
    bench.now += KEPT + SECOND;
    assert!(bench.known("c1").is_empty());
    bench.note("npm run build", "c1", Place::Here);
    assert_eq!(bench.known("c1"), [":npm run build here"]);
    assert_eq!(
        bench.store.checkouts.values().map(Vec::len).sum::<usize>(),
        1
    );

    // Many checkouts and many checks: the oldest go.
    let one = bench.store.checkouts.values().next().unwrap()[0].clone();
    let at = unix_secs(bench.now);
    for nth in 0..MAX_CHECKOUTS + 5 {
        let typed = Typed {
            at: at - 1000 + nth as u64,
            ..one.clone()
        };
        let name = format!("/old/{nth:03}");
        bench.store.checkouts.insert(name, vec![typed]);
    }
    bench.note("npm run build", "c1", Place::Here);
    assert_eq!(bench.store.checkouts.len(), MAX_CHECKOUTS);
    assert!(!bench.store.checkouts.contains_key("/old/005"));
    assert!(bench.store.checkouts.contains_key("/old/006"));

    let want = |nth: usize| Want {
        at: at - 1000 + nth as u64,
        said: true,
        ..Want::default()
    };
    for nth in 0..MAX_WANTS + 5 {
        let name = format!("check {nth:03}");
        let wants = BTreeMap::from([(name.clone(), want(nth))]);
        bench.store.repositories.insert(name.clone(), wants);
        let of_one = bench.store.repositories.entry("/one".to_owned());
        of_one.or_default().insert(name, want(nth));
    }
    bench.learn(Lesson::CameBack(Lack::Said));
    assert_eq!(bench.store.repositories.len(), MAX_REPOSITORIES);
    assert_eq!(bench.store.repositories["/one"].len(), MAX_WANTS);
    assert!(!bench.store.repositories["/one"].contains_key("check 004"));
    assert!(bench.store.repositories["/one"].contains_key("check 005"));
    assert!(bench.want().is_some());
}

#[test]
fn the_notes_are_read_as_they_were_written() {
    let mut bench = Bench::new();
    bench.note("cd web && npm run build", "c1", Place::Here);
    bench.note("npm run build", "c1", Place::There);
    bench.learn(Lesson::CameBack(Lack::Perhaps));
    let folder = bench.project.path().join("home");
    let path = folder.join(".contextstream").join(STORE_FILE);
    bench.store.write(&path).unwrap();
    assert_eq!(Store::read(&path), bench.store);
    let beside = std::fs::read_dir(path.parent().unwrap()).unwrap();
    assert_eq!(beside.count(), 1, "nothing is left beside it");
    // A damaged file, one of another version, and none.
    for text in ["{\"version\":1,\"checkouts\":", "{\"version\":2}", "[]", ""] {
        std::fs::write(&path, text).unwrap();
        assert_eq!(Store::read(&path), Store::default(), "{text}");
    }
    assert_eq!(Store::read(&folder), Store::default());
    // What an older or a newer one leaves out is no harm.
    let text = "{\"version\":1,\"checkouts\":{\"/a\":[{\"folder\":\"\",\"line\":\"x\",\"code\":\"c\",\"at\":1,\"more\":2}]}}";
    std::fs::write(&path, text).unwrap();
    assert_eq!(Store::read(&path).checkouts["/a"][0].line, "x");
}

#[test]
fn a_check_goes_alone_until_the_service_says_what_it_lacks() {
    let mut bench = Bench::new();
    let build = "cd web && npm run build";
    bench.note(build, "c1", Place::Here);
    assert_eq!(bench.first("c1"), "alone");
    // It comes back: its build goes there, and it once more.
    let sent = "web:npm run build here";
    assert_eq!(bench.once_more(Lack::Said, "c1"), sent);
    assert_eq!(bench.once_more(Lack::Perhaps, "c1"), sent);
    bench.learn(Lesson::CameBack(Lack::Said));
    bench.note(build, "c1", Place::There);
    bench.learn(Lesson::Stood);
    // The build is there, and stays while only tests change.
    assert_eq!(bench.first("c1"), "alone");
    // New code, and nobody has built it.
    assert_eq!(bench.first("c2"), "here");
    assert_eq!(bench.begins("c2", true), "alone");
    assert_eq!(bench.once_more(Lack::Said, "c2"), "");
    // Built: this time at once.
    bench.note(build, "c2", Place::Here);
    assert_eq!(bench.first("c2"), sent);
    assert_eq!(bench.begins("c2", true), sent);
}

#[test]
fn a_build_that_was_there_is_sent_again_where_the_service_misses_it() {
    let mut bench = Bench::new();
    let build = "cd web && npm run build";
    bench.note(build, "c1", Place::There);
    assert_eq!(bench.once_more(Lack::Said, "c1"), "web:npm run build there");
    // A test that never passed there is most likely the test's own.
    assert_eq!(bench.once_more(Lack::Perhaps, "c1"), "");
}

#[test]
fn a_check_that_may_lack_something_is_never_kept_here_for_it() {
    let mut bench = Bench::new();
    bench.learn(Lesson::CameBack(Lack::Perhaps));
    assert_eq!(bench.first("c1"), "alone");
    let build = "cd web && npm run build";
    bench.note(build, "c1", Place::Here);
    assert_eq!(bench.first("c1"), "alone");
    assert_eq!(
        bench.once_more(Lack::Perhaps, "c1"),
        "web:npm run build here"
    );
    // In vain once, and that was not it: a day without another try.
    bench.learn(Lesson::InVain);
    assert_eq!(bench.first("c1"), "alone");
    assert_eq!(bench.once_more(Lack::Perhaps, "c1"), "");
    bench.now += DAY + SECOND;
    assert_eq!(
        bench.once_more(Lack::Perhaps, "c1"),
        "web:npm run build here"
    );
    // It was the build after all: now it is sure.
    bench.learn(Lesson::Stood);
    assert_eq!(bench.first("c1"), "web:npm run build here");
    assert_eq!(bench.first("c2"), "here");
}

#[test]
fn a_check_whose_builds_do_not_help_rests() {
    let mut bench = Bench::new();
    bench.note("npm run build", "c1", Place::Here);
    bench.note("cd web && npm run build", "c1", Place::Here);
    bench.learn(Lesson::CameBack(Lack::Said));
    // First those of its own folder, then all of them.
    assert_eq!(bench.first("c1"), "web:npm run build here");
    bench.learn(Lesson::InVain);
    assert_eq!(
        bench.first("c1"),
        ":npm run build here, web:npm run build here"
    );
    bench.learn(Lesson::InVain);
    assert!(bench.want().unwrap().rests(bench.now));
    assert_eq!(bench.first("c1"), "here");
    assert_eq!(bench.begins("c1", true), "alone");
    assert_eq!(bench.once_more(Lack::Said, "c1"), "");
    // A day later all of it is asked anew.
    bench.now += DAY + SECOND;
    assert_eq!(bench.first("c1"), "alone");
    assert_eq!(bench.once_more(Lack::Said, "c1"), "web:npm run build here");
}

#[test]
fn a_build_of_another_folder_is_sent_where_its_own_did_not_do() {
    let mut bench = Bench::new();
    bench.note("cd api && npm run build", "c1", Place::Here);
    // There is no other: it may be the one.
    assert_eq!(bench.once_more(Lack::Said, "c1"), "api:npm run build here");
    bench.note("cd web && npm run build", "c1", Place::Here);
    assert_eq!(bench.once_more(Lack::Said, "c1"), "web:npm run build here");
    // Its own is there and it lacks something all the same.
    bench.note("cd web && npm run build", "c1", Place::There);
    assert_eq!(
        bench.once_more(Lack::Perhaps, "c1"),
        "api:npm run build here, web:npm run build both"
    );
}

#[test]
fn what_was_typed_after_a_missing_build_is_sent_with_it() {
    let mut bench = Bench::new();
    let line = "cd web && npm run generate && npm run build && npm run build:css";
    bench.note(line, "c1", Place::Here);
    bench.learn(Lesson::CameBack(Lack::Said));
    let all = "web:npm run generate here, web:npm run build here, web:npm run build:css here";
    assert_eq!(bench.first("c1"), all);
    bench.note("cd web && npm run generate", "c1", Place::There);
    assert_eq!(
        bench.first("c1"),
        "web:npm run build here, web:npm run build:css here"
    );
    bench.note("cd web && npm run build:css", "c1", Place::There);
    assert_eq!(
        bench.first("c1"),
        "web:npm run build here, web:npm run build:css both"
    );
    // Never more than a few: the last ones.
    bench.note("cd web && npm run build:a", "c1", Place::Here);
    bench.note("cd web && npm run build:b", "c1", Place::Here);
    let sent = bench.first("c1");
    assert_eq!(sent.split(", ").count(), MOST_ALONG);
    assert!(sent.ends_with("build:b here"), "{sent}");
}

#[test]
fn a_check_that_stands_alone_needs_nothing() {
    let mut bench = Bench::new();
    bench.learn(Lesson::CameBack(Lack::Said));
    assert_eq!(bench.first("c1"), "here");
    // Its config makes the build by now, and once a day that is seen.
    bench.now += DAY - SECOND;
    assert_eq!(bench.first("c1"), "here");
    bench.now += SECOND + SECOND;
    assert_eq!(bench.first("c1"), "alone");
    bench.learn(Lesson::StoodAlone);
    assert_eq!(bench.want(), None);
    assert!(bench.store.repositories.is_empty());

    // One that is proven is remembered longer, and still looked at each day.
    bench.learn(Lesson::Stood);
    bench.now += DAY + SECOND;
    assert!(bench.want().is_some());
    assert_eq!(bench.first("c1"), "alone");
    bench.note("cd web && npm run build", "c1", Place::Here);
    assert_eq!(bench.first("c1"), "web:npm run build here");
    bench.now += KEPT;
    assert_eq!(bench.want(), None);
}

#[test]
fn the_switch_is_read_as_the_others_are() {
    for value in ["off", " OFF ", "0", "false", "no", "disabled"] {
        assert!(off(Some(value)), "{value}");
    }
    for value in [None, Some(""), Some("on"), Some("1"), Some("always")] {
        assert!(!off(value), "{value:?}");
    }
}

/// A package with these scripts in a folder of its own.
fn package(scripts: &[(&str, &str)]) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let scripts: BTreeMap<_, _> = scripts.iter().copied().collect();
    let manifest = serde_json::json!({ "name": "app", "scripts": scripts });
    write(temp.path(), "package.json", &manifest.to_string());
    temp
}

#[test]
fn a_build_is_seen_beside_whatever_else_a_line_runs() {
    for line in [
        "npm run build",
        "cd web && npm run build 2>&1 | tail -5",
        "npm run build && npm test",
        "npm run lint; pnpm build:e2e > /dev/null 2>&1; echo $?",
        "for app in a b; do npm run build -w $app; done",
        "VITE_TOKEN=x npm run build",
    ] {
        assert!(builds(line), "{line}");
    }
    for line in [
        "npm test",
        "npx tsc --noEmit && npm run lint",
        "echo npm run build",
        "grep -rn 'npm run build' docs",
        "cat build.log",
        "echo 'npm run build",
        "",
    ] {
        assert!(!builds(line), "{line}");
    }
}

#[test]
fn other_languages_tools_leave_files_too() {
    let nowhere = Path::new("/nowhere/at/all");
    for line in [
        "npm run build",
        "cargo build --release",
        "cargo install --path .",
        "go build -o app ./internal/x",
        "go build -o=app ./...",
        "go build ./cmd/app",
        "make",
        "make build",
        "make -j8 web-build",
        "make -j8",
        "make -C web",
        "make CC=clang",
        "make clean build",
        "just build",
        "task generate",
        "ninja",
        "cmake --build out",
        "gradle assembleDebug",
        "./gradlew :app:bundleRelease",
        "mvn -q package",
        "dotnet publish -c Release",
        "swift build",
        "zig build",
        "flutter build web",
        "uv build",
        "python -m build",
        "wasm-pack build --target web",
        "deno compile main.ts",
        "deno task build",
        "node build.mjs",
        "node scripts/build.js --minify",
        "bash scripts/build.sh",
        "./scripts/build-web.sh",
        "python3 tools/generate.py",
        "bash -c 'npm run build'",
        "ls && node build.mjs",
    ] {
        assert!(may_leave_files(line, nowhere), "{line}");
    }
    for line in [
        "npm test",
        "cargo test",
        "cargo check --workspace",
        "cargo clippy",
        "go vet ./...",
        "go test ./cmd/app",
        "go build ./...",
        "go build ./internal/x",
        "go build ./cmd/a ./cmd/b",
        "make test",
        "make lint",
        "make --version",
        "make -n",
        "just",
        "just test",
        "ninja -t clean",
        "gradle test",
        "mvn test",
        "dotnet test",
        "deno task test",
        "node server.js",
        "node test/build.test.js",
        "node scripts/check.mjs build",
        "python -m pytest",
        "python3 manage.py migrate",
        "npm ci",
        "ls build",
        "echo build $?",
        "tail -5 build.log",
        "",
    ] {
        assert!(!may_leave_files(line, nowhere), "{line}");
    }
}

#[test]
fn go_leaves_a_file_only_of_one_package_that_is_a_program() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    write(
        dir,
        "main.go",
        "// Command app.\npackage main // import \"x\"\n",
    );
    write(dir, "tools/gen/gen.go", "package main\n");
    write(dir, "internal/x/x.go", "package x\n\nvar main = 1\n");
    write(dir, "internal/x/a_test.go", "package main\n");
    write(dir, "cmd/shared/shared.go", "package shared\n");
    for line in [
        "go build",
        "go build .",
        "go build -v ./tools/gen",
        "cd tools && go build ./gen",
    ] {
        assert!(may_leave_files(line, dir), "{line}");
    }
    // Its files say it, and not the folder's name.
    for line in [
        "go build ./internal/x",
        "go build ./cmd/shared",
        "go build ./...",
        "go build . ./tools/gen",
        "cd internal/x && go build",
    ] {
        assert!(!may_leave_files(line, dir), "{line}");
    }
}

#[test]
fn a_script_is_what_it_runs() {
    let temp = package(&[
        ("test", "node --test"),
        ("pretest", "npm run compile"),
        ("compile", "tsc -p ."),
        ("lint", "eslint ."),
        ("types", "tsc --noEmit"),
        ("all", "npm run lint && npm run types"),
        ("ci", "run-s lint build:*"),
        ("quick", "npm-run-all --parallel lint types"),
        ("build:web", "vite build"),
        ("postdeploy", "npm run build:web"),
        ("deploy", "echo done"),
        ("loop", "npm run loop"),
        ("there", "cd web && npm test"),
        ("unit", "vitest run"),
    ]);
    let dir = temp.path();
    write(
        dir,
        "web/package.json",
        r#"{"scripts": {"test": "npm run unit", "unit": "vite build && vitest run", "lint": 7}}"#,
    );
    write(dir, "src/deep/index.ts", "");
    let runs = |line: &str, folder: &str| may_leave_files(line, &dir.join(folder));
    for line in [
        "npm test",
        "npm t",
        "pnpm test -- --watch=false",
        "npm run ci",
        "npm run deploy",
        "npm run there",
        "npx run-s types compile",
        "npm --prefix web run unit",
        "pnpm -C web unit",
        "cd web && npm test",
        "timeout 60 npm test 2>&1 | tail -3",
    ] {
        assert!(runs(line, ""), "{line}");
    }
    for line in [
        "npm run lint",
        "npm run types",
        "npm run all",
        "npm run quick",
        "npm run unit",
        "npm run loop",
        "npm run unknown",
        "npm --prefix web run lint",
        // A package that only the manager finds.
        "npm test -w web",
    ] {
        assert!(!runs(line, ""), "{line}");
    }
    // The nearest package above is the one that is asked.
    assert!(runs("npm test", "src/deep"));
    assert!(runs("npm test", "web"));
    assert!(!runs("npm run lint", "web"));

    // A manifest that can't be read tells nothing.
    write(
        dir,
        "broken/package.json",
        r#"{"scripts": {"test": "vite build""#,
    );
    let long = "x".repeat(MANIFEST_MOST_BYTES as usize);
    let big = format!(r#"{{"scripts": {{"test": "vite build"}}, "x": "{long}"}}"#);
    write(dir, "big/package.json", &big);
    assert!(!runs("npm test", "broken"));
    assert!(!runs("npm test", "big"));

    // One that runs itself takes nothing from the others.
    let around = package(&[
        ("all", "npm run step && npm run round"),
        ("round", "npm run round"),
        ("step", "npm run deep"),
        ("deep", "vite build"),
    ]);
    assert!(may_leave_files("npm run all", around.path()));

    // Nor is a chain of scripts followed for ever.
    let mut chain: Vec<(String, String)> = (0..2 * MOST_SCRIPTS)
        .map(|at| (format!("s{at}"), format!("npm run s{}", at + 1)))
        .collect();
    chain[MOST_SCRIPTS / 2].1 = "vite build".to_owned();
    let as_text = |chain: &[(String, String)]| -> tempfile::TempDir {
        let scripts: Vec<_> = chain
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        package(&scripts)
    };
    assert!(may_leave_files("npm run s0", as_text(&chain).path()));
    chain[MOST_SCRIPTS / 2].1 = format!("npm run s{}", MOST_SCRIPTS / 2 + 1);
    chain.last_mut().unwrap().1 = "vite build".to_owned();
    assert!(!may_leave_files("npm run s0", as_text(&chain).path()));
}

#[test]
fn a_linter_and_the_compiler_itself_have_no_use_for_a_build() {
    for (build, line) in [
        ("npm run build", "npx eslint ."),
        ("npm run build", "npm run lint"),
        ("npm run build", "pnpm lint:css"),
        ("npm run build", "npm run lint 2>&1 | tail -5"),
        ("npm run build", "npx prettier --check src"),
        ("npm run build", "npx next lint"),
        ("npm run build", "uv run ruff check ."),
        ("npm run build", "python -m mypy src"),
        ("npm run build", "bundle exec rubocop"),
        ("npm run build", "cargo fmt --check"),
        ("npm run build", "npm run lint && npx eslint docs"),
        ("cargo build", "cargo test"),
        ("cargo build --release 2>&1 | tail -3", "cargo clippy"),
        ("cd api && go build ./cmd/app", "go vet ./..."),
    ] {
        assert!(has_no_use_for(build, line), "{build} | {line}");
    }
    for (build, line) in [
        ("npm run build", "npm test"),
        ("npm run build", "npx tsc --noEmit"),
        ("npm run build", "npm run build:worker"),
        ("npm run build", "npm run lint && npm test"),
        ("npm run build", "cargo test"),
        ("npm run build", "go vet ./..."),
        ("npm run build", "uv run pytest"),
        ("npm run build", "node dist/main.js"),
        ("npm run build", "cat dist/index.html"),
        ("npm run build", "nice -n 5 cat dist/index.html"),
        ("npm run build", "bash -c 'cat dist/index.html'"),
        ("cargo build", "npm test"),
        ("npm run build && cargo build", "cargo test"),
        ("npm run build", ""),
    ] {
        assert!(!has_no_use_for(build, line), "{build} | {line}");
    }
}

#[test]
fn an_install_from_what_was_built_is_no_plain_install() {
    for line in [
        "npm ci",
        "npm install",
        "npm i --no-audit",
        "npm add left-pad",
        "pnpm i --frozen-lockfile",
        "yarn",
        "yarn install --immutable",
        "bun install",
        "pip install -r requirements.txt",
        "uv sync --all-extras",
        "bundle install",
        "cargo fetch",
        "go mod download",
        "cd web && npm ci",
        "npm ci && pnpm install",
    ] {
        assert!(installs(line), "{line}");
    }
    for line in [
        "npm install -g .",
        "npm i ../shared",
        "npm i ./app-1.0.0.tgz",
        "npm i app-1.0.0.tgz",
        "npm i file:lib",
        "pip install .",
        "pip install -e .",
        "pip install dist/app-1.0-py3-none-any.whl",
        "npm run install",
        "npm ci && npm test",
        "npm publish",
        "yarn build",
        "",
    ] {
        assert!(!installs(line), "{line}");
    }
}

#[test]
fn a_script_or_target_that_clears_away_is_known_by_its_name() {
    for line in [
        "npm run clean",
        "pnpm clean:dist",
        "yarn build:clean",
        "make clean",
        "make -C web clean all",
        "just clean",
        "./gradlew clean assemble",
        "mvn -q clean package",
        "npx turbo run clean",
        "cd web && npm run clean",
    ] {
        assert!(cleans(line), "{line}");
    }
    for line in [
        "npm run build",
        "npm test -- clean",
        "make build",
        "echo clean",
        "npx eslint clean",
        "cleancss -o x.css y.css",
        "",
    ] {
        assert!(!cleans(line), "{line}");
    }
}

#[test]
fn what_stays_on_another_machine_is_told_of_a_build_that_passed_and_of_a_report() {
    let nowhere = Path::new("/nowhere/at/all");
    let there = |line: &str, passed: bool| stays_there(line, nowhere, passed);
    assert_eq!(there("npm run build", true), Some("the files it built"));
    assert_eq!(there("npm run build", false), None);
    let report = Some("the files of its report");
    assert_eq!(there("npx playwright test", true), report);
    assert_eq!(there("npx playwright test", false), report);
    let both = "npm run build && npx playwright test";
    assert_eq!(there(both, true), Some("the files it built"));
    assert_eq!(there(both, false), report);
    for line in [
        "npm test",
        "cargo test",
        "go build ./...",
        "echo npm run build",
    ] {
        assert_eq!(there(line, true), None, "{line}");
    }
}

#[test]
fn a_suite_and_a_coverage_run_leave_a_report() {
    let temp = package(&[
        ("e2e", "playwright test"),
        ("test", "vitest run"),
        ("coverage", "vitest run --coverage"),
        ("ci", "npm run e2e"),
    ]);
    let leaves = |line: &str| leaves_a_report(line, temp.path());
    for line in [
        "npx playwright test",
        "pnpm exec playwright test a.spec.ts --project=smoke",
        "PWDEBUG=0 timeout 60 npx playwright test 2>&1 | tail -5",
        "npm run e2e",
        "npm run ci",
        "npm run coverage",
        "npm test -- --coverage",
        "uv run pytest --cov=app",
        "npm run lint && npx playwright test",
    ] {
        assert!(leaves(line), "{line}");
    }
    for line in [
        "npx playwright test --list",
        "npx playwright install",
        "npx playwright show-report",
        "npm test",
        "npm test -- --no-coverage",
        "echo playwright test",
        "",
    ] {
        assert!(!leaves(line), "{line}");
    }
}
