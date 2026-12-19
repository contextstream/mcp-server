use super::*;
use serde_json::json;
use std::process::Command as Std;

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Std::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn check(dir: &str, config: &str) -> Option<TypeCheck> {
    Some(TypeCheck {
        dir: dir.to_string(),
        config: config.to_string(),
    })
}

/// A Next.js-shaped project: its config includes the framework's file and
/// generated types, which git ignores.
fn next_project(prefix: &str) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git_ok(dir, &["init", "-q"]);
    let at = |rel: &str| {
        if prefix.is_empty() {
            rel.to_string()
        } else {
            format!("{prefix}/{rel}")
        }
    };
    write(dir, ".gitignore", "node_modules/\nnext-env.d.ts\n.next/\n");
    write(
        dir,
        &at("tsconfig.json"),
        r#"{
  // the framework writes next-env.d.ts and .next/types
  "compilerOptions": { "strict": true, "noEmit": true, },
  "include": ["next-env.d.ts", "**/*.ts", "**/*.tsx", ".next/types/**/*.ts", ".next/dev/types/**/*.ts",],
  "exclude": ["node_modules"],
}"#,
    );
    write(
        dir,
        &at("app/page.tsx"),
        "export default function Page() { return null }\n",
    );
    git_ok(dir, &["add", "-A"]);
    git_ok(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "app",
        ],
    );
    temp
}

fn no_screen() -> impl FnMut(&str, &Path, u64) -> Option<String> {
    |_, _, _| None
}

#[test]
fn a_plain_type_check_is_read_in_every_form_the_compiler_is_launched() {
    for (command, expected) in [
        ("npx tsc --noEmit", check("", "tsconfig.json")),
        (
            "npx --no-install tsc --noEmit --pretty false",
            check("", "tsconfig.json"),
        ),
        (
            "pnpm exec tsc --noEmit -p tsconfig.app.json",
            check("", "tsconfig.app.json"),
        ),
        ("pnpm tsc -p . --noEmit", check("", "tsconfig.json")),
        (
            "yarn tsc --project web --noEmit",
            check("", "web/tsconfig.json"),
        ),
        ("npm exec -- tsc --noEmit", check("", "tsconfig.json")),
        ("npm exec tsc -- --noEmit", check("", "tsconfig.json")),
        ("cd web && npx tsc --noEmit", check("web", "tsconfig.json")),
        (
            "cd ./apps/site/ && npx tsc --noEmit 2>&1",
            check("apps/site", "tsconfig.json"),
        ),
        (
            "cd web && npx tsc --noEmit 2>&1 | tail -50",
            check("web", "tsconfig.json"),
        ),
        ("npx tsc --noEmit | head -n 20", check("", "tsconfig.json")),
        ("node_modules/.bin/tsc --noEmit", check("", "tsconfig.json")),
        (
            "./node_modules/.bin/tsc --noEmit",
            check("", "tsconfig.json"),
        ),
        (
            "web/node_modules/.bin/tsc --noEmit -p web",
            check("", "web/tsconfig.json"),
        ),
    ] {
        assert_eq!(parse(command), expected, "{command}");
    }
}

#[test]
fn anything_else_is_no_check_this_reads() {
    for command in [
        "tsc --noEmit", // whatever the shell finds
        "npx tsc",      // writes output
        "npx tsc --noEmit --noEmit",
        "npx tsc --noEmit --skipLibCheck", // a flag this does not read
        "npx tsc --noEmit -p a.json -p b.json",
        "npx tsc --noEmit -p /abs/tsconfig.json",
        "npx tsc --noEmit -p ../other",
        "npx tsc --noEmit -p 'x y'",
        "npx tsc --noEmit --pretty",
        "npx tsc --noEmit --watch",
        "npx tsc -b",
        "npx next typegen && npx tsc --noEmit", // the command writes the generated files itself
        "cd .. && npx tsc --noEmit",
        "cd /abs && npx tsc --noEmit",
        "cd web; npx tsc --noEmit",
        "npx tsc --noEmit | grep error",
        "npx tsc --noEmit > out.txt",
        "npx tsc --noEmit $FLAGS",
        "web/node_modules/.bin/tsc --noEmit", // one package's compiler on the root's project
        "xnode_modules/.bin/tsc --noEmit",
        "npm run typecheck",
        "",
    ] {
        assert_eq!(parse(command), None, "{command}");
    }
}

#[test]
fn a_config_is_json_without_its_comments_and_trailing_commas() {
    let text = r#"{
  // a line comment
  "a": "keeps // and /* inside a string, and a comma, }",
  /* a block
     comment */ "b": [1, 2, 3,],
  "c": { "d": "\"quoted\" ,]" , },
}"#;
    let value: Value = serde_json::from_str(&strip_jsonc(text)).expect("valid JSON");
    assert_eq!(
        value,
        json!({"a": "keeps // and /* inside a string, and a comma, }", "b": [1, 2, 3], "c": {"d": "\"quoted\" ,]"}})
    );
    assert_eq!(strip_jsonc("{\"x\": 1 /* never closed"), "{\"x\": 1  ");
}

#[test]
fn the_paths_a_config_names_come_from_the_nearest_config_that_sets_them_each_from_its_own_folder() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    write(
        dir,
        "base/tsconfig.base.json",
        r#"{ "include": ["types/global.d.ts", "src"], "files": ["base-only.ts"] }"#,
    );
    write(
        dir,
        "node_modules/@scope/config/tsconfig.json",
        r#"{ "compilerOptions": { "strict": true } }"#,
    );
    write(
        dir,
        "web/tsconfig.json",
        r#"{ "extends": ["../base/tsconfig.base.json", "@scope/config"], "include": ["next-env.d.ts", "**/*.ts", ".next/types/**/*.ts", "generated"] }"#,
    );
    let (literal, folders) = included_paths(&dir.join("web/tsconfig.json")).expect("read");
    let web = lexical(&dir.join("web"));
    assert_eq!(
        literal,
        vec![
            lexical(&dir.join("base/base-only.ts")),
            web.join("next-env.d.ts")
        ],
        "files from the base, relative to it; the include of the config that sets it"
    );
    assert_eq!(
        folders,
        vec![web.join(".next/types"), web.join("generated")],
        "`**/*.ts` is the config's own folder"
    );

    // A base alone sets them for a config that does not.
    write(
        dir,
        "only/tsconfig.json",
        r#"{ "extends": "../base/tsconfig.base.json" }"#,
    );
    let (literal, folders) = included_paths(&dir.join("only/tsconfig.json")).expect("read");
    assert_eq!(
        literal,
        vec![
            lexical(&dir.join("base/base-only.ts")),
            lexical(&dir.join("base/types/global.d.ts"))
        ]
    );
    assert_eq!(folders, vec![lexical(&dir.join("base/src"))]);

    // A chain that cannot be read, or a list that is not one of strings, is no answer.
    for (name, text) in [
        ("missing", r#"{ "extends": "./nowhere.json" }"#),
        ("cycle", r#"{ "extends": "./cycle.json" }"#),
        ("odd", r#"{ "include": "next-env.d.ts" }"#),
        ("mixed", r#"{ "include": ["a.ts", 3] }"#),
        ("broken", r#"{ "include": ["#),
    ] {
        write(dir, &format!("{name}.json"), text);
        assert_eq!(
            included_paths(&dir.join(format!("{name}.json"))),
            None,
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_next_projects_type_check_names_the_ignored_paths_and_carries_what_the_compiler_reads_there(
) {
    let temp = next_project("");
    let dir = temp.path();
    // Nothing generated yet: the paths are named all the same, and nothing is carried.
    let found = find(dir, "", "npx tsc --noEmit", None, &mut no_screen()).await;
    assert_eq!(
        found,
        Found::Inputs {
            exact: vec![
                "next-env.d.ts".into(),
                ".next/types".into(),
                ".next/dev/types".into()
            ],
            carry: vec![]
        }
    );
    // Once the framework wrote them: its file and its types, not the other files there.
    write(dir, "next-env.d.ts", "/// <reference types=\"next\" />\n");
    write(dir, ".next/types/routes.d.ts", "export {}\n");
    write(dir, ".next/types/app/page.ts", "export {}\n");
    write(dir, ".next/types/cache.json", "{}\n");
    write(dir, ".next/cache/build.bin", "warm\n");
    let found = find(
        dir,
        "",
        "npx tsc --noEmit 2>&1 | tail -20",
        None,
        &mut no_screen(),
    )
    .await;
    assert_eq!(
        found,
        Found::Inputs {
            exact: vec![
                "next-env.d.ts".into(),
                ".next/types".into(),
                ".next/dev/types".into()
            ],
            carry: vec![
                "next-env.d.ts".into(),
                ".next/types/app/page.ts".into(),
                ".next/types/routes.d.ts".into()
            ]
        }
    );
}

#[tokio::test]
async fn a_check_in_a_folder_names_its_paths_from_the_repositorys_top() {
    let temp = next_project("web");
    let dir = temp.path();
    write(dir, "web/next-env.d.ts", "// types\n");
    for (folder, command) in [
        ("", "cd web && npx tsc --noEmit"),
        ("web", "npx tsc --noEmit"),
    ] {
        let found = find(dir, folder, command, None, &mut no_screen()).await;
        assert_eq!(
            found,
            Found::Inputs {
                exact: vec![
                    "web/next-env.d.ts".into(),
                    "web/.next/types".into(),
                    "web/.next/dev/types".into()
                ],
                carry: vec!["web/next-env.d.ts".into()]
            },
            "{folder:?} {command}"
        );
    }
}

#[tokio::test]
async fn what_git_does_not_ignore_is_sent_as_ever_and_another_command_is_left_alone() {
    let temp = next_project("");
    let dir = temp.path();
    write(dir, ".gitignore", "node_modules/\n");
    write(
        dir,
        "next-env.d.ts",
        "// tracked, or at least not ignored\n",
    );
    assert_eq!(
        find(dir, "", "npx tsc --noEmit", None, &mut no_screen()).await,
        Found::Nothing
    );
    assert_eq!(
        find(dir, "", "npm run typecheck", None, &mut no_screen()).await,
        Found::Nothing
    );
    assert_eq!(
        find(
            dir,
            "",
            "npx tsc --noEmit -p missing.json",
            None,
            &mut no_screen()
        )
        .await,
        Found::Nothing
    );
}

#[tokio::test]
async fn a_check_whose_ignored_inputs_cannot_go_as_they_are_stays_here_and_says_why() {
    let temp = next_project("");
    let dir = temp.path();
    write(dir, "next-env.d.ts", "// types\n");
    write(dir, ".next/types/routes.d.ts", "export {}\n");
    let reason = |found: Found| match found {
        Found::StayHere(why) => why,
        other => panic!("expected the check to stay here, got {other:?}"),
    };

    // A file this client never sends.
    let why = reason(
        find(
            dir,
            "",
            "npx tsc --noEmit",
            None,
            &mut |path: &str, _: &Path, _| {
                (path == ".next/types/routes.d.ts")
                    .then(|| "it is listed in .contextignore".to_string())
            },
        )
        .await,
    );
    assert!(
        why.contains("never sends (it is listed in .contextignore)"),
        "{why}"
    );
    assert!(why.starts_with("the type check reads what git ignores here (next-env.d.ts, .next/types, .next/dev/types)"), "{why}");

    // A session whose service did not say what it had.
    let why = reason(
        find(
            dir,
            "",
            "npx tsc --noEmit",
            session_unheard().or(Some("no word")),
            &mut no_screen(),
        )
        .await,
    );
    assert!(
        why.ends_with("no word") || why.contains("did not say"),
        "{why}"
    );

    // A link at or under a path: the service never follows one.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            dir.join("next-env.d.ts"),
            dir.join(".next/types/linked.d.ts"),
        )
        .unwrap();
        let why = reason(find(dir, "", "npx tsc --noEmit", None, &mut no_screen()).await);
        assert!(
            why.contains("a link or special file is at or under .next/types"),
            "{why}"
        );
        std::fs::remove_file(dir.join(".next/types/linked.d.ts")).unwrap();
    }

    // More than the call may carry.
    for n in 0..=CARRY_FILES_MAX {
        write(dir, &format!(".next/types/many/{n}.ts"), "export {}\n");
    }
    let why = reason(find(dir, "", "npx tsc --noEmit", None, &mut no_screen()).await);
    assert!(
        why.contains(&format!("over {CARRY_FILES_MAX} files")),
        "{why}"
    );
}

#[test]
fn an_answer_is_believed_only_when_it_says_what_the_run_had_at_the_paths_named() {
    let named = json!({"type": "hello", "exact": ["next-env.d.ts"]});
    let plain = json!({"type": "hello"});
    let said =
        json!({"type": "result", "ran": true, "exit": 0, "exact": {"next-env.d.ts": "carried"}});
    let silent = json!({"type": "result", "ran": true, "exit": 0});
    let refused = json!({"type": "result", "ran": false, "exit": 75, "refused": "busy"});
    assert!(unheard(&named, &silent), "a worker from before the change");
    assert!(!unheard(&named, &said));
    assert!(
        !unheard(&named, &refused),
        "a refusal is no answer to believe or set aside"
    );
    assert!(!unheard(&plain, &silent), "a call that named nothing");
    assert!(!unheard(&json!({"exact": []}), &silent));
    assert!(
        unheard(&named, &json!({"ran": true, "exact": "carried"})),
        "a map, or nothing"
    );
}
