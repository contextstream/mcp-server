use super::*;
use crate::hook_handlers::command_rewrite::rewrite_routed;
use crate::hook_handlers::line_folders::LineFolders;
use mcp_client::check_routing::{self, Why};
use mcp_client::command_hints::{Cache, CachedTool, Hints};
use std::cell::RefCell;

/// One check as the tool of these tests takes it: what the real one takes, in few words.
const TAKEN: &str = r"^(?:[A-Z][A-Z0-9_]*=[^ ]+ )*(?:timeout \d+ )?(?:(?:npm|pnpm|yarn)(?: --dir \S+)?(?: run)? (?:build|test|lint|typecheck|check|e2e)(?::[\w-]+)*|(?:npx|pnpm exec) (?:vite build|next build|eslint|tsc (?:--noEmit|-b)|vitest run|playwright test|prettier --check)|cargo (?:check|clippy|test)|go (?:build|vet|test))(?: [\w./:=@,+-]+)*$";

fn hints() -> Cache {
    let tool = CachedTool {
        name: "check".to_owned(),
        transport: "stream".to_owned(),
        attachments: vec!["checkout_snapshot".to_owned()],
        hints: Hints {
            argument: "command".to_owned(),
            cwd_argument: None,
            patterns: vec![TAKEN.to_owned()],
            never: Vec::new(),
        },
    };
    Cache::new("id", "https://api.example", vec![tool])
}

/// A line as somebody types it, and what this machine knows of its checks.
#[derive(Clone, Copy)]
struct Typed<'a> {
    line: &'a str,
    folder: &'a Path,
    /// Checks that take a moment here, by a part of their words.
    quick: &'a [&'a str],
    /// Checks that the service sent back lately.
    refused: &'a [&'a str],
}

impl<'a> Typed<'a> {
    fn new(line: &'a str) -> Self {
        Self {
            line,
            folder: Path::new("/work/app"),
            quick: &[],
            refused: &[],
        }
    }

    fn route(&self, check: &str) -> Route {
        let one_of = |words: &[&str]| words.iter().any(|word| check.contains(word));
        if one_of(self.refused) {
            Route::Here(Why::HostRefusedIt)
        } else if one_of(self.quick) {
            Route::Here(Why::FastHere)
        } else {
            Route::Hosted(Why::NothingKnown)
        }
    }

    /// Its checks in their order: the ones that go, and the ones that stay.
    fn sides(&self) -> (Vec<String>, Vec<String>) {
        let asked = RefCell::new(Vec::new());
        let rewrite = rewrite_routed(
            &serde_json::json!({ "command": self.line }),
            "/bin/b",
            &hints().matcher(),
            LineFolders::from(self.folder, None),
            &|check, _| {
                asked.borrow_mut().push(check.to_owned());
                self.route(check)
            },
            &|line, _| line.to_owned(),
        );
        let kept: Vec<String> = rewrite
            .kept_here
            .into_iter()
            .map(|kept| kept.check)
            .collect();
        let mut gone = asked.into_inner();
        for check in &kept {
            let at = gone.iter().position(|one| one == check);
            gone.remove(at.expect("a check that was asked about"));
        }
        let output = rewrite.output.map(|output| output.to_string());
        assert_eq!(output.is_some(), !gone.is_empty(), "{}", self.line);
        let output = output.unwrap_or_default();
        assert_eq!(output.matches("run --tool").count(), gone.len(), "{output}");
        (gone, kept)
    }
}

/// Every check of the line goes.
#[track_caller]
fn all_go(typed: Typed<'_>) {
    let (gone, kept) = typed.sides();
    assert!(
        !gone.is_empty() && kept.is_empty(),
        "{}: {kept:?} stays",
        typed.line
    );
}

/// Every check of the line stays.
#[track_caller]
fn all_stay(typed: Typed<'_>) {
    let (gone, kept) = typed.sides();
    assert!(
        gone.is_empty() && !kept.is_empty(),
        "{}: {gone:?} goes",
        typed.line
    );
}

/// These checks go, and the others stay.
#[track_caller]
fn only(typed: Typed<'_>, going: &[&str]) {
    let (gone, kept) = typed.sides();
    assert_eq!(gone, going, "{}", typed.line);
    assert!(!kept.is_empty(), "{}", typed.line);
}

#[test]
fn a_build_goes_where_nothing_on_its_line_wants_the_files() {
    for line in [
        "cd /srv/app && npm run build",
        "npm run build; echo done",
        "npm run build; echo \"exit $?\"; echo ${PIPESTATUS[0]}",
        "npm run build > build.log 2>&1; tail -5 build.log",
        "npm run build > $S/b.log 2>&1; echo \"exit $?\" >> $S/b.log; tail -n 5 $S/b.log",
        "npm run build &> \"$OUT\"; grep -c warn \"$OUT\"",
        "npm run build 2>&1 | tee dist.log; grep -c warn dist.log",
        "npm run build 2>&1 | grep -vE 'dist/|gzip' | tail -20; echo done",
        "npm run build; [ $? -eq 0 ] && echo ok",
        "npm run build || exit 1; date -u; sleep 1",
        "time npm run build && true",
        "ls && npm run build",
        "ls dist; npm run build",
        "node -v; npm run build",
        "npm run build && cd ../api",
        "npm run build && cd distribution",
        "npm run build && sudo -n true",
        "npm run build; env | sort",
        "npm run build && command cat src/index.ts",
        "npm run build && timeout 5 tail -n 3 src/index.ts",
        "npm run build && /usr/bin/tail -n 3 src/index.ts",
        "npm run build && grep -e dist -e out src/index.ts",
        "npm run build && seq 3 | xargs -n 1 echo",
        "npm run build && git -C . commit -m out",
        "npm run build && gh pr create --title 'dist/ goes on the list'",
        "npm run build 2>&1 | tee /tmp/out/build.txt",
        "npm run build && echo 'well?'",
        "npm run build && echo 2 \\* 3",
        "npm run build; [ -n \"$x\" ] && echo set",
        "npm run build && echo '$(ls dist)'",
        "npm run build && echo \"\\$(ls dist)\"",
        "npm run build; echo $((n + 1))",
        "npm run build && cd ../api && pwd",
        "npm run build && git add -A && git commit -m 'put dist/ on the list' && git push",
        "npm run build && git status --short",
        "npm run build && git -C ../api log --oneline -3",
        "npm run build && npm ci",
        "npm run build && sed -n 1,20p src/index.ts",
        "npm run build && grep -rn 'dist' src | head -3",
        "npm run build && grep -n outDir vite.config.ts",
        "npm run build && awk '{print $1}' src/words.ts",
        "npm run build && cut -d , -f 2 package.json",
        "npm run build && cat package.json",
        "npm run build && cat ~/.npmrc /etc/hosts",
        "npm run build && test -f src/index.ts && echo there",
        "npm run build && ls src",
        "npm run build && find src -name '*.ts' -newer x",
        "npm run build && ssh box 'cd /srv/app && ls dist'",
        "npm run build && which node && command -v npm",
        "npm run build; kill %1; pkill -f 'node dist/server.js'; wait",
        "npm run build && rm -rf dist",
        "npm run build; npm test; rm -rf dist",
        "npm run build && rm -rf dist && npm run lint",
        "npm run build; rm -rf node_modules/.cache",
        "npm run build && mkdir -p notes && touch notes/x.md",
        "npm run build && x=$(git rev-parse HEAD) && echo $x",
        "npm run build && echo \"built at $(date -u)\"",
        "npm run build && seq 3 | xargs -n1 echo",
        "npm run build && seq 3 | xargs",
        "npm run build && grep -c x src/index.ts",
        "npm run build && grep -rnA 3 x src",
        "npm run build && grep -f words.txt -c src/index.ts",
        "npm run build && sort -t , -k 2 src/words.ts",
        "npm run build && awk -F , -v n=2 '{print $n}' src/words.ts",
        "npm run build && jq --arg name dist '.scripts[$name]' package.json",
        "npm run build && rg -g '*.ts' -m 1 dist",
        "npm run build; cat <<'EOF' > notes.md\n$(ls dist)\nEOF",
        "npm run build; cat <<EOF > notes.md\nsee dist/index.html\nEOF",
        "npm run build # and look at dist/",
        "if npm run build; then echo yes; else echo no; fi",
        "for i in 1 2; do npm run build; done",
        "for i in 1 2; do ls dist; done; npm run build",
        "( npm run build )",
        "npm run build && printf '%s\\n' \"why?\"",
        "rm -rf node_modules/.vite coverage && npm run build",
        "rm -f build.log && npm run build",
        "rm src/old.ts && npm run build",
        "git clean -fd && npm run build",
        "mkdir -p logs && npm run build > logs/b.log",
        "cp a.ts src/b.ts && npm run build",
    ] {
        all_go(Typed::new(line));
    }
}

#[test]
fn a_build_stays_where_something_on_its_line_may_want_the_files() {
    for line in [
        "npm run build && node dist/main.js",
        "npm run build && npx gh-pages -d dist",
        "npm run build && rsync -a dist/ box:/srv/",
        "npm run build && scp -r dist box:/srv",
        "npm run build && docker build .",
        "npm run build && npm publish",
        "npm run build && npm pack --dry-run",
        "npm run build && npm install -g .",
        "npm run build && npm start",
        "npm run build && npm run preview",
        "npm run build && cp -r dist /srv",
        "npm run build && sudo cp -r dist /srv",
        "npm run build && mv dist public",
        "npm run build && cat dist/index.html",
        "npm run build && sudo -E timeout 5 cat dist/index.html",
        "npm run build && head -c 100 out/index.html",
        "npm run build && grep -c x dist/index.html",
        "npm run build && grep -rn x",
        "npm run build && grep -e x .",
        "npm run build && grep -rnA 3 x dist",
        "npm run build && awk -f print.awk dist/words.csv",
        "npm run build && grep -f dist/words.txt src/index.ts",
        "npm run build && cat src/generated/api.ts",
        "npm run build && head types/index.d.ts",
        "npm run build && sort -k 2 out/words.csv",
        "npm run build && jq --arg name x '.[$name]' dist/manifest.json",
        "npm run build && jq .version build/manifest.json",
        "npm run build && cd dist && ls",
        "npm run build && cd dist && echo there",
        "npm run build 2>&1 | tail -5; ls dist",
        "npm run build; ls",
        "npm run build; ls -la",
        "npm run build && find . -name '*.map'",
        "npm run build && du -sh .",
        "npm run build && stat dist/index.html",
        "npm run build && diff -r dist ../old",
        "npm run build && diff <(ls dist) list.txt",
        "npm run build && tar czf /tmp/app.tgz dist",
        "npm run build && gh release create v1 dist/app.zip",
        "npm run build && gh release create v1 *.zip",
        "npm run build && gh release upload v1 app.zip out/*",
        "npm run build 2>&1 | tail -3; test -f dist/index.html && echo built",
        "npm run build; [ -d .next ] && echo built",
        "npm run build; [ dist/index.html -nt src/index.ts ] && echo new",
        "npm run build; [[ -s \"$FILE\" ]] && echo built",
        "npm run build; git diff --exit-code dist && echo 'up to date'",
        "npm run build && git add -f .",
        "npm run build && git status --ignored",
        "npm run build && git stash -a",
        "npm run build && echo dist/*",
        "npm run build && echo 'dist\\'*",
        "npm run build && echo \"it's $(ls dist)\"",
        "npm run build && echo \"$(wc -c < dist/main.js)\"",
        "npm run build && x=$(cat dist/version.txt)",
        "npm run build && x=`ls dist | head -1`",
        "npm run build && wc -c < dist/main.js",
        "npm run build && cat <<< \"$(ls dist)\"",
        "npm run build; cat <<EOF > notes.md\n$(ls dist)\nEOF",
        "npm run build; cat <<EOF > notes.md\n`ls dist`\nEOF",
        "npm run build && for f in */*.html; do echo $f; done",
        "npm run build && for f in dist/a.js; do gzip $f; done",
        "npm run build && for f in a b; do cat dist/$f; done",
        "npm run build && ls dist/*.js | xargs -n1 gzip",
        "npm run build && echo dist/index.html | xargs cat",
        "npm run build && cat list | xargs -I {} cp {} /srv",
        "npm run build && chmod +x dist/cli.js",
        "npm run build && touch dist/.nojekyll",
        "npm run build && rm dist/main.js.map",
        "npm run build && echo example.org > dist/CNAME",
        "npm run build && . dist/env.sh",
        "npm run build && ./dist/cli --version",
        "npm run build && \"$TOOL\" --check",
        "npm run build && nohup node server.js",
        "npm run build && env A=1 node server.js",
        "npm run build && python3 -m http.server -d dist",
        "npm run build && open dist/index.html",
        "npm run build && bash -c 'ls dist'",
        "npm run build && bash -c 'cat dist/index.html'",
        "npm run build && sh -c 'npm run lint; cat < dist/index.html'",
        "npm run build && nice cat dist/index.html",
        "npm run build && (cd dist && ls)",
        "npm run build && { ls dist; }",
        "npm run build & wait; npm run build; ls dist",
        "npm run build | node summary.mjs dist",
        "npm run build | tee dist/build.txt",
        "npm run build > dist/build.log",
        "npm run build; npm test | tee dist/test.log",
        "if npm run build; then ls dist; fi",
        "while ! test -f dist/ok; do npm run build; done",
        "for i in 1 2; do ls dist; npm run build; done",
        "show() { ls dist; }; npm run build; show",
        "function show { ls dist; }; npm run build; show",
        "npm run build; show() { ls dist; }; show",
        "npm test; npm run build; npm test; ls dist",
    ] {
        let (gone, kept) = Typed::new(line).sides();
        let build = |checks: &[String]| checks.iter().any(|check| check == "npm run build");
        assert!(!build(&gone) && build(&kept), "{line}: {gone:?} goes");
    }
}

#[test]
fn a_build_stays_where_the_way_was_cleared_for_it_or_something_put_there() {
    for line in [
        // For the next round, and for a check that is not to find the files.
        "for i in 1 2; do npm run build; rm -rf dist; done",
        "clear_up() { rm -rf dist; }; npm run build; clear_up",
        "npm run build && rm -rf dist && npm test",
        "npm run build; npm run clean; npm test",
        "npm run build; echo MODE=e2e > .env.local; npm test",
        "rm -rf dist && npm run build",
        "rm -rf .next out; npm run build",
        "rm -rf \"$OUT\"; npm run build",
        "rm dist/index.html; npm run build",
        "rmdir dist; npm run build",
        "npx rimraf dist && npm run build",
        "npm run clean && npm run build",
        "make clean && npm run build",
        "find dist -name '*.map' -delete; npm run build",
        "git clean -fdx && npm run build",
        "mkdir -p dist && npm run build",
        "cp -r public/ dist/ && npm run build",
        "cp .env.example .env && npm run build",
        "echo MODE=e2e > .env.local && npm run build",
        "echo example.org > dist/CNAME; npm run build",
        "ln -s /srv/dist dist; npm run build",
    ] {
        all_stay(Typed::new(line));
    }
    // What a check prints is written here, wherever it runs.
    for line in [
        "npm run build; npm run lint > dist/lint.txt",
        "npm run build; npm run lint | tee dist/lint.txt",
        "npm run lint > dist/lint.txt; npm run build",
        "npm run lint | tee dist/lint.txt; npm run build && npm test",
        "npm run lint > .env.local; npm run build",
    ] {
        only(Typed::new(line), &["npm run lint"]);
    }
    for line in [
        "npm run lint > dist.log; npm run build",
        "npm run lint | tee /tmp/dist/lint.txt; npm run build",
        "mkdir -p /tmp/dist && npm run build",
        // It clears the way for itself, where it runs.
        "npm run build:clean; npm test",
    ] {
        all_go(Typed::new(line));
    }
}

#[test]
fn a_build_and_the_checks_after_it_run_on_one_side() {
    let built = "cd /srv/app && npm run build; npm test";
    all_go(Typed::new(built));
    // The test takes a moment here, but the build goes.
    let quick_test = Typed {
        quick: &["npm test"],
        ..Typed::new(built)
    };
    all_go(quick_test);
    // The build is quick and stays, so the files are here.
    let quick_build = Typed {
        quick: &["npm run build"],
        ..Typed::new(built)
    };
    all_stay(quick_build);
    // The service would send the test back.
    let refused = Typed {
        refused: &["npm test"],
        ..Typed::new(built)
    };
    all_stay(refused);
    let refused_build = Typed {
        refused: &["npm run build"],
        ..Typed::new(built)
    };
    all_stay(refused_build);

    let long = "npm run lint; npm run typecheck; npm run build; npm run lint:css; npm test";
    all_go(Typed::new(long));
    // Only what may read the files goes by where they are.
    let refused = Typed {
        refused: &["npm test"],
        ..Typed::new(long)
    };
    only(
        refused,
        &["npm run lint", "npm run typecheck", "npm run lint:css"],
    );
    let looked_at = format!("{long}; ls dist");
    let going = ["npm run lint", "npm run typecheck", "npm run lint:css"];
    only(Typed::new(&looked_at), &going);
    // A linter stays where it is quick, and takes no build with it.
    let quick_lint = Typed {
        quick: &["lint"],
        ..Typed::new(long)
    };
    only(
        quick_lint,
        &["npm run typecheck", "npm run build", "npm test"],
    );

    // As Coflow's desktop is checked.
    let suite = "pnpm build:e2e >/dev/null 2>&1; echo build $?; pnpm exec playwright test --project=smoke --reporter=list 2>&1 | grep -E 'passed|failed' | cut -c1-200";
    all_go(Typed::new(suite));
    all_stay(Typed {
        quick: &["build:e2e"],
        ..Typed::new(suite)
    });
    // More than one build.
    let two = "npm run build && npm run build:worker && npm test";
    all_go(Typed::new(two));
    all_stay(Typed {
        quick: &["npm run build:worker"],
        refused: &["npm test"],
        ..Typed::new(two)
    });
    all_go(Typed {
        quick: &["npm run build:worker"],
        ..Typed::new(two)
    });
    let deployed = format!("{two} && npm run deploy");
    all_stay(Typed::new(&deployed));
}

#[test]
fn checks_after_a_build_that_no_tool_takes_stay_with_its_files() {
    for line in [
        "npx prisma generate && npx tsc --noEmit && node server.js",
        "node scripts/build.mjs; npm test",
        "node scripts/build.mjs; cargo test",
        "bash scripts/build.sh > b.log 2>&1; npx vitest run",
        "$S/build.sh > b.log; npm test",
        "$WEB/node_modules/.bin/tsc -p .; npm test",
        "npm run build; cargo test; ls dist",
        "make build && npm test",
        "npm run build & wait; npm test",
        "npm run build < /dev/null; npm test",
        "x=$(npm run build); npm test",
        "bash -c 'npm run build'; npm test",
        "npm install && npm run prepare:generate && npm test",
        "cargo build --release && npm test",
    ] {
        all_stay(Typed::new(line));
    }
    // The compiler goes by its own folder, and a linter by the sources.
    for line in [
        "cargo build && cargo test",
        "cargo build --release && ./target/release/app; cargo clippy",
        "npx prisma generate && npm run lint",
        "go generate ./... && go vet ./...",
        "ls build && npm test",
        "echo build; npm test",
        "$TOOLS/tsc 20; npm test",
        "npm ci && npm test",
    ] {
        all_go(Typed::new(line));
    }
    only(
        Typed::new("go build ./cmd/app && go vet ./... && ./app"),
        &["go vet ./..."],
    );
    // Of all packages Go leaves no file.
    all_go(Typed::new("go build ./... && go test ./... && ls"));
    only(
        Typed::new("npm test; npm run build; ls dist"),
        &["npm test"],
    );
}

/// A check in a loop or a function runs after a build that stands behind it.
#[test]
fn what_may_run_again_after_a_build_counts_as_after_it() {
    let typed = |line| Typed {
        refused: &["npm run build"],
        ..Typed::new(line)
    };
    all_stay(typed("for i in 1 2; do npm test; npm run build; done"));
    all_stay(typed("while true; do npm test; npm run build; done"));
    all_stay(typed(
        "until false; do npm test; for i in 1 2; do npm run build; done; done",
    ));
    all_stay(typed("check() { npm test; }; npm run build; check"));
    all_stay(typed("check () (npm test); npm run build; check"));
    all_stay(typed("function check { npm test; }; npm run build; check"));
    // This loop is over, and these words open none and name no function.
    for line in [
        "for i in 1 2; do npm test; done; npm run build",
        "npm test; for i in 1 2; do npm run build; done",
        "if (npm test); then npm run build; fi",
        "files=(a b); npm test; npm run build",
        "[[ $x =~ (a|b) ]] && npm test; npm run build",
        "npm test; (npm run build)",
    ] {
        only(typed(line), &["npm test"]);
    }
}

#[test]
fn a_suite_stays_where_its_pictures_are_looked_at() {
    for line in [
        "npx playwright test; ls test-results",
        "npx playwright test 2>&1 | tail -20; cat playwright-report/index.html",
        "npx playwright test a.spec.ts && cp test-results/a/1.png $S/",
        "npx playwright test; cd web/test-results/a; ls",
        "npx playwright test; echo \"$(ls test-results | wc -l)\"",
        "npx playwright test; for f in test-results/*; do cp $f /tmp; done",
        "npx playwright test; wc -c < test-results/.last-run.json",
        "npx playwright test; npx playwright show-report",
        "npm run build; npx playwright test; ls test-results",
        "for i in 1 2; do ls test-results; npx playwright test; done",
        // The words of a failure.
        "npm run build; npx playwright test; cat test-results/a/error-context.md",
    ] {
        all_stay(Typed::new(line));
    }
    for line in [
        "npx playwright test; echo $?",
        "npx playwright test; ls src",
        "npx playwright test; rm -rf test-results",
        "npx playwright test 2>&1 | grep -v test-results | tail -5",
        "npx playwright test > s.log; grep -v test-results s.log",
        "npx playwright test --list; ls test-results",
        "ls test-results; npx playwright test",
        "npx vitest run; ls test-results",
    ] {
        all_go(Typed::new(line));
    }
    only(
        Typed::new("npm run lint; npx playwright test; ls test-results"),
        &["npm run lint"],
    );
}

/// The scripts are read in the folder the line runs them in.
#[test]
fn a_script_is_asked_what_it_runs() {
    let temp = tempfile::tempdir().unwrap();
    let write = |file: &str, text: &str| {
        let file = temp.path().join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    write(
        "package.json",
        r#"{"scripts": {"test": "vitest run", "check": "tsc -b && vitest run", "e2e": "playwright test"}}"#,
    );
    write(
        "web/package.json",
        r#"{"scripts": {"pretest": "npm run build", "test": "vitest run --coverage", "build": "vite build"}}"#,
    );
    let typed = |line| Typed {
        folder: temp.path(),
        ..Typed::new(line)
    };
    all_go(typed("npm test; ls dist"));
    all_stay(typed("cd web && npm test; ls dist"));
    all_stay(typed("npm run check; ls dist"));
    all_go(typed("npm run check; echo $?"));
    all_stay(typed("npm run e2e; ls test-results"));
    all_go(typed("npm test; ls coverage"));
    all_stay(typed("cd web; npm test; cat coverage/lcov.info"));
}

/// What a wrapper runs is the check, and the build of a line is known behind one.
#[test]
fn a_build_behind_a_queue_wrapper_is_one_too() {
    let slot = check_routing::queue_wrappers(Some("queue-slot"));
    let asked = |line: &str| {
        let rewrite = rewrite_routed(
            &serde_json::json!({ "command": line }),
            "/bin/b",
            &hints().matcher(),
            LineFolders::from(Path::new("/work/app"), None),
            &|_, _| Route::Hosted(Why::NothingKnown),
            &|line, _| check_routing::without_queue_wrapper(line, &slot).into_owned(),
        );
        rewrite.kept_here.len()
    };
    assert_eq!(asked("queue-slot npm run build; queue-slot npm test"), 0);
    assert_eq!(
        asked("queue-slot npm run build; queue-slot npm test; ls dist"),
        2
    );
}

/// Lines made up at random of builds, of checks that read what a build left, of commands that look
/// at it, clear it away or have nothing to do with it, in lists, groups, `if`s, loops and functions.
#[cfg(unix)]
struct Typist {
    state: u64,
    /// Versions of the source and functions so far: each has a number of its own.
    named: usize,
}

#[cfg(unix)]
impl Typist {
    const BUILDS: &'static [&'static str] = &[
        "npm run build",
        "npm run build",
        "npm run build",
        "npm run build:worker",
        "npm run build:bad",
        "npx vite build",
        "npx vite build",
        // These no tool takes.
        "node build.mjs",
        "make build",
    ];
    const CHECKS: &'static [&'static str] = &[
        "npm test",
        "npm test",
        "npx vitest run",
        "npx tsc --noEmit",
        "npx playwright test",
        "npm run lint",
        "npx eslint src",
    ];
    /// How the output of either is taken.
    const TAKEN_TO: &'static [&'static str] = &[
        "",
        "",
        "",
        " > /dev/null 2>&1",
        " > build.log 2>&1",
        " 2>&1 | tail -1",
        " 2>&1 | tee build.log",
        " | grep -v dist/",
        " | grep -c built",
    ];
    const HARMLESS: &'static [&'static str] = &[
        "true",
        ":",
        "echo done",
        "echo \"exit $?\"",
        "echo 'dist/*'",
        "printf '%s\\n' \"why?\"",
        "date > /dev/null",
        "sleep 0",
        "pwd > /dev/null",
        "cat src/version",
        "grep -n v src/version",
        "grep -c x src/version",
        "wc -l src/version",
        "wc -l < src/version",
        "ls src",
        "sed -n 1p src/version",
        "x=$(cat src/version); echo \"$x\"",
        "echo \"$(cat src/version)\"",
        "test -f src/version && echo sources",
        "[ $? -eq 0 ] && echo well",
        "for f in a b; do echo $f; done",
        "tail -1 build.log 2>/dev/null",
        "git status --short",
        "git add -A && git commit -m 'dist/ goes on the list'",
        "npm ci",
        "ssh box 'cat dist/index.html'",
        "mkdir -p notes",
        "kill %9 2>/dev/null",
        "echo a | xargs -n1 echo",
        "cat > notes.md <<'EOF'\n$(cat dist/index.html)\nEOF\n",
        "cat <<EOF\nsee dist/index.html\nEOF\n",
    ];
    const LOOK: &'static [&'static str] = &[
        "cat dist/index.html",
        "cat < dist/index.html",
        "ls dist",
        "ls",
        "LC_ALL=C ls",
        "echo dist/*",
        "head -c 3 dist/index.html",
        "tail -n 1 dist/index.html",
        "grep -c v dist/index.html",
        "grep -e v dist/index.html",
        "grep -rl v . | sort",
        "grep -rl v | sort",
        "awk '{print $1}' dist/index.html",
        "sed -n 1p dist/index.html",
        "sort -k 1 dist/index.html",
        "wc -c < dist/index.html",
        "stat -c %s dist/index.html",
        "sha256sum dist/index.html",
        "cmp dist/index.html src/version && echo same",
        "diff dist/index.html src/version",
        "find . -name '*.html' | sort",
        "find dist -type f | sort",
        "du -a dist | cut -f 2 | sort",
        "tar cf - dist | tar tf - | sort",
        "cp -r dist copy && ls copy",
        "x=$(cat dist/index.html); echo \"$x\"",
        "x=`ls dist`; echo \"$x\"",
        "echo \"there: $(ls dist | wc -l)\"",
        "cat <<< \"$(ls dist)\"",
        "cat <<EOF\n$(cat dist/index.html)\nEOF\n",
        "test -f dist/index.html && echo built",
        "[ -s dist/index.html ] || echo empty",
        "[[ -d dist ]] && echo built",
        "for f in dist/*; do echo $f; done",
        "for f in index.html env.sh; do cat dist/$f; done",
        "while read -r line; do echo $line; done < dist/index.html",
        "ls dist | xargs -n1 echo",
        "echo dist/index.html | xargs cat",
        "( cd dist && ls )",
        ". dist/env.sh",
        "bash -c 'cat dist/index.html'",
        "nice cat dist/index.html",
        "sudo cat dist/index.html",
        "timeout 5 cat dist/index.html",
        "command cat dist/index.html",
        "env A=1 cat dist/index.html",
        "node dist/main.js",
        "npx gh-pages -d dist",
        "npm publish",
        "npm start",
        "npm install -g .",
        "make test",
        "docker build .",
        "npm test | node summary.mjs dist",
    ];
    /// What clears the files away, or puts some there.
    const CHANGE: &'static [&'static str] = &[
        "rm -rf dist",
        "rm -rf dist",
        "rm -f dist/index.html",
        "npm run clean",
        "npx rimraf dist",
        "make clean",
        "git clean -fdx",
        "mkdir -p dist",
        "touch dist/.nojekyll",
        "echo x > dist/extra",
        "cp src/version dist/version",
        "mv dist old && mkdir dist",
        "npm test > dist/test.log",
        "npm run build > dist/build.log",
    ];

    fn below(&mut self, most: usize) -> usize {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        (self.state % most as u64) as usize
    }

    fn one_of<'t>(&mut self, texts: &[&'t str]) -> &'t str {
        texts[self.below(texts.len())]
    }

    /// Commands one after the other, ended so that a new line may follow.
    fn list(&mut self, depth: usize, most: usize) -> String {
        let mut line = String::new();
        for at in 0..1 + self.below(most) {
            if at > 0 && !line.ends_with('\n') {
                line += self.one_of(&["; ", "; ", "; ", "\n", " && ", " && ", " || ", " ||\n"]);
            }
            line += &self.command(depth);
        }
        line
    }

    fn command(&mut self, depth: usize) -> String {
        match self.below(if depth == 0 { 20 } else { 26 }) {
            0..=4 => self.one_of(Self::BUILDS).to_owned() + self.one_of(Self::TAKEN_TO),
            5..=8 => self.one_of(Self::CHECKS).to_owned() + self.one_of(Self::TAKEN_TO),
            9..=13 => self.one_of(Self::HARMLESS).to_owned(),
            14 | 15 => self.one_of(Self::LOOK).to_owned(),
            16 => self.one_of(Self::CHANGE).to_owned(),
            17 => {
                self.named += 1;
                format!("echo v{} > src/version", self.named)
            }
            18 => {
                let build = self.one_of(Self::BUILDS);
                format!("{{ {build} > /dev/null & wait; }}")
            }
            19 => {
                let check = self.one_of(&["npm run build", "npm test", "npx vite build"]);
                format!("(cd web && {check})")
            }
            20 => format!("( {}\n)", self.list(depth - 1, 3)),
            21 => format!("{{ {}\n}}", self.list(depth - 1, 3)),
            22 => {
                let test = self.command(0);
                let (then, other) = (self.list(depth - 1, 2), self.list(depth - 1, 2));
                let test = if test.ends_with('\n') {
                    "true".to_owned()
                } else {
                    test
                };
                format!("if {test}; then {then}\nelse {other}\nfi")
            }
            23 => format!("for i in 1 2; do {}\ndone", self.list(depth - 1, 3)),
            24 => format!(
                "n=0; while [ $n -lt 2 ]; do n=$((n + 1)); {}\ndone",
                self.list(depth - 1, 3)
            ),
            _ => {
                let body = self.list(depth - 1, 2);
                let between = self.list(0, 2);
                self.named += 1;
                let name = format!("again{}", self.named);
                match between.trim_end_matches('\n') {
                    text if text.contains('\n') => format!("{name}() {{ {body}\n}}; {name}"),
                    text => format!("{name}() {{ {body}\n}}; {text}; {name}"),
                }
            }
        }
    }
}

/// The programs of [`Typist`], as functions of a shell. `$ROOT` is the checkout a line is typed in,
/// `$THERE` the one on the runner's machine, and `$LOG` what is seen of the line. `remote` stands for
/// `contextstream-mcp`: it runs the check there, on the sources as they are here, or here if that is
/// the one the runner refuses.
#[cfg(unix)]
const PROGRAMS: &str = r#"
TIMEFORMAT=
says() { printf '%s\n' "$*" >> "$LOG"; }
build() {
    command mkdir -p dist
    command cp src/version dist/index.html
    printf 'echo "env %s"\n' "$(command cat src/version)" > dist/env.sh
    says "built $(command cat src/version) in ${PWD#"$ROOT"}/"
    echo "dist/ built"
}
clear_away() { case "$PWD" in "$ROOT"*) command rm -rf dist ;; esac; }
looks() {
    says "$*: $(command cat dist/index.html 2> /dev/null || echo none) of $(command ls dist 2> /dev/null | tr '\n' ' ')"
    echo "1 passed"
}
lints() { says "lint: $(command cat src/version)"; }
npm() {
    case "$*" in
        "run build") build ;;
        "run build:worker") command mkdir -p dist; command cp src/version dist/worker.js; says "built a worker" ;;
        "run build:bad") clear_away; says "built nothing"; return 1 ;;
        "run clean") clear_away ;;
        "run lint") lints ;;
        ci) ;;
        *) looks npm "$@" ;;
    esac
}
npx() {
    case "$*" in
        "vite build") build ;;
        "eslint src") lints ;;
        "rimraf dist") clear_away ;;
        *) looks npx "$@" ;;
    esac
}
node() { case "$*" in build.mjs) build ;; *) command cat > /dev/null; looks node "$@" ;; esac; }
make() { case "$*" in build) build ;; clean) clear_away ;; *) looks make "$@" ;; esac; }
docker() { looks docker "$@"; }
git() { case "$*" in "clean -fdx") clear_away ;; esac; }
ssh() { :; }
sudo() { "$@"; }
timeout() { shift; "$@"; }
rm() { case "$PWD" in "$ROOT"*) command rm "$@" ;; esac; }
remote() (
    if [ "$5" != "$REFUSED" ]; then
        at="${PWD#"$ROOT"}"
        for one in . web; do command cp "$ROOT/$one/src/version" "$THERE/$one/src/version"; done
        ROOT="$THERE"
        builtin cd "$THERE$at" || exit 98
    fi
    eval "$5"
)
run() (
    ROOT="$BASE/$1/$2" THERE="$BASE/$1/there" LOG="$BASE/$1/$2.log" REFUSED="$3"
    builtin cd "$ROOT" || exit 99
    . "$BASE/$1/$2.sh" >> "$LOG" 2>&1 < /dev/null
    wait
)
"#;

/// Real shells run such lines twice: as they were typed, and as the hook changes them, with the
/// checks that go run in another checkout, where an older build lies. From the first build on every
/// command has to see the same.
#[cfg(unix)]
#[test]
fn every_command_after_a_build_sees_what_it_saw_on_one_machine() {
    let scratch = tempfile::tempdir().unwrap();
    let base = scratch.path().canonicalize().unwrap();
    let told = |name: &str| std::env::var(name).ok()?.parse::<usize>().ok();
    let lines = told("SHELL_TEST_LINES").unwrap_or(500);
    let mut typist = Typist {
        state: 0x9e37_79b9_7f4a_7c15 ^ told("SHELL_TEST_SEED").unwrap_or(0) as u64,
        named: 0,
    };
    let checkout = |folder: &Path| {
        for project in ["", "web"] {
            let project = folder.join(project);
            std::fs::create_dir_all(project.join("src")).unwrap();
            std::fs::create_dir_all(project.join("dist")).unwrap();
            std::fs::write(project.join("src/version"), "v0\n").unwrap();
            std::fs::write(project.join("dist/index.html"), "old\n").unwrap();
        }
    };
    let hints = hints();
    let matcher = hints.matcher();
    let mut typed = Vec::new();
    let mut script = format!("BASE='{}'\n{PROGRAMS}", base.display());
    for at in 0..lines {
        let line = typist.list(2, 6);
        let folder = base.join(at.to_string());
        for side in ["typed", "handed", "there"] {
            checkout(&folder.join(side));
        }
        let refused = match typist.below(3) {
            0 => typist.one_of(&["npm run build", "npm test", "npx vitest run"]),
            _ => "",
        };
        let state = RefCell::new(&mut typist);
        let mut gone = 0;
        let rewrite = rewrite_routed(
            &serde_json::json!({ "command": line }),
            "remote",
            &matcher,
            LineFolders::from(Path::new("/work/app"), None),
            &|check, _| match state.borrow_mut().below(6) {
                _ if check == refused => Route::Here(Why::HostRefusedIt),
                0 => Route::Here(Why::FastHere),
                _ => Route::Hosted(Why::NothingKnown),
            },
            &|line, _| line.to_owned(),
        );
        let handed = match &rewrite.output {
            None => line.clone(),
            Some(output) => {
                let command = &output["hookSpecificOutput"]["updatedInput"]["command"];
                command.as_str().unwrap().to_owned()
            }
        };
        for build in ["npm run build", "npx vite build"] {
            gone += handed.matches(&format!("-- '{build}")).count();
        }
        std::fs::write(folder.join("typed.sh"), format!("{line}\n")).unwrap();
        std::fs::write(folder.join("handed.sh"), format!("{handed}\n")).unwrap();
        script += &format!("run {at} typed\nrun {at} handed '{refused}'\n");
        typed.push((line, handed, gone));
    }
    script += "echo whole\n";
    std::fs::write(base.join("all.sh"), script).unwrap();

    let shell = std::process::Command::new("bash")
        .args(["--noprofile", "--norc"])
        .arg(base.join("all.sh"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&shell.stderr);
    assert!(shell.stdout.ends_with(b"whole\n"), "{said}");

    // Where a shell names the script it reads, the two have different names.
    let seen = |at: usize, side: &str| {
        let folder = base.join(at.to_string());
        let log = std::fs::read(folder.join(format!("{side}.log"))).unwrap_or_default();
        let log = String::from_utf8_lossy(&log).into_owned();
        let own = format!("{}/{side}.sh", folder.display());
        let lines = log.lines().map(|line| line.replace(&own, "the line"));
        lines
            .skip_while(|line| !line.starts_with("built "))
            .collect::<Vec<_>>()
    };
    let (mut built_there, mut built_here, mut wrong) = (0, 0, Vec::new());
    for (at, (line, handed, gone)) in typed.iter().enumerate() {
        let (as_typed, as_handed) = (seen(at, "typed"), seen(at, "handed"));
        match as_typed.is_empty() {
            true => {}
            false if *gone > 0 => built_there += 1,
            false => built_here += 1,
        }
        if as_typed != as_handed {
            wrong.push(format!(
                "{line}\n== handed over\n{handed}\n== typed\n{}\n== handed over\n{}",
                as_typed.join("\n"),
                as_handed.join("\n")
            ));
        }
    }
    println!("{built_there} built there, {built_here} here");
    wrong.sort_by_key(String::len);
    assert!(
        wrong.is_empty(),
        "{} of {lines}, {built_there} built there:\n{}",
        wrong.len(),
        wrong[..wrong.len().min(4)].join("\n\n########\n")
    );
    assert!(
        built_there > lines / 20 && built_here > lines / 4,
        "{built_there} built there, {built_here} here"
    );
}
