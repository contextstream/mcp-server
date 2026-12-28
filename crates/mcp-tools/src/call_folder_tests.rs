//! Which folder a call is about, on checkouts that git itself made.

use super::*;
use crate::client_identity::run_with_client_name;
use mcp_client::host_session::run_from;
use tempfile::TempDir;

fn git(folder: &Path, args: &[&str]) {
    let mut git = std::process::Command::new("git");
    for set in [
        "user.name=t",
        "user.email=t@t.example",
        "commit.gpgsign=false",
    ] {
        git.args(["-c", set]);
    }
    for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        git.env_remove(variable);
    }
    let out = git.args(args).current_dir(folder).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {said}");
}

/// A repository at `folder` with a commit and a folder `web` in it.
fn repository(folder: PathBuf) -> PathBuf {
    std::fs::create_dir_all(folder.join("web")).unwrap();
    std::fs::write(folder.join("web/a.txt"), "a\n").unwrap();
    git(&folder, &["init", "-q", "-b", "main"]);
    git(&folder, &["add", "-A"]);
    git(&folder, &["commit", "-q", "-m", "start"]);
    folder
}

struct Desk {
    _temp: TempDir,
    top: PathBuf,
    shop: PathBuf,
}

impl Desk {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let top = real(temp.path()).unwrap();
        let shop = repository(top.join("shop"));
        Self {
            _temp: temp,
            top,
            shop,
        }
    }

    /// Another checkout of the shop.
    fn side(&self) -> PathBuf {
        git(
            &self.shop,
            &["worktree", "add", "-q", "-b", "side", "../side"],
        );
        self.top.join("side")
    }

    fn in_the_shop(&self) -> Caller {
        Caller {
            session: Some(self.shop.clone()),
            ..Caller::default()
        }
    }
}

fn shown(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// The top and the folder below it that a call is about.
fn placed(place: Result<CallFolder, Unplaced>) -> (PathBuf, String) {
    let place = place.unwrap();
    (place.top().to_path_buf(), place.below_top())
}

fn refused<T: std::fmt::Debug>(place: Result<T, Unplaced>) -> String {
    match place {
        Err(Unplaced::Because(why)) => why,
        other => panic!("{other:?}"),
    }
}

const ASKS: &str = "Call it again with `cwd`: the absolute path of the folder you are working in";

#[test]
fn a_call_is_about_the_folder_it_names() {
    let desk = Desk::new();
    let side = desk.side();
    let other = repository(desk.top.join("other"));
    let loose = desk.top.join("loose");
    std::fs::create_dir(&loose).unwrap();
    for is_claude_code in [false, true] {
        let caller = Caller {
            is_claude_code,
            ..desk.in_the_shop()
        };
        let of = |folder: &Path| placed(caller.place(Some(shown(folder))));
        assert_eq!(of(&desk.shop), (desk.shop.clone(), String::new()));
        assert_eq!(of(&side), (side.clone(), String::new()));
        assert_eq!(of(&side.join("web")), (side.clone(), "web".to_string()));
        assert_eq!(of(&other.join("web")), (other.clone(), "web".to_string()));
        assert_eq!(of(&loose), (loose.clone(), String::new()));
        let gone = refused(caller.place(Some(shown(&desk.top.join("gone")))));
        let expected = format!("there is no folder {} on", desk.top.join("gone").display());
        assert!(
            gone.starts_with(&expected) && gone.ends_with(ASKS),
            "{gone}"
        );
        // A file is no folder.
        refused(caller.place(Some(shown(&side.join("web/a.txt")))));
    }
}

#[test]
fn a_call_that_names_none_is_about_the_only_checkout_there_is() {
    let desk = Desk::new();
    let caller = desk.in_the_shop();
    let shop = |below: &str| (desk.shop.clone(), below.to_string());
    for cwd in [None, Some(""), Some("  "), Some("."), Some("./")] {
        assert_eq!(placed(caller.place(cwd)), shop(""), "{cwd:?}");
    }
    for cwd in ["web", "./web", " web/ ", "web/../web"] {
        assert_eq!(placed(caller.place(Some(cwd))), shop("web"), "{cwd}");
    }
    // A session in a folder of it: from the top, as before.
    let inside = Caller {
        session: Some(desk.shop.join("web")),
        ..Caller::default()
    };
    assert_eq!(placed(inside.place(None)), shop(""));
    assert_eq!(placed(inside.place(Some("web"))), shop("web"));
    refused(inside.place(Some("nowhere")));
    let nowhere = refused(Caller::default().place(None));
    assert!(nowhere.ends_with(ASKS), "{nowhere}");
    assert_eq!(
        placed(Caller::default().place(Some(shown(&desk.shop)))),
        shop("")
    );
}

#[test]
fn with_another_checkout_on_the_machine_it_does_nothing() {
    let desk = Desk::new();
    let side = desk.side();
    for session in [&desk.shop, &side, &side.join("web")] {
        let caller = Caller {
            session: Some(session.clone()),
            ..Caller::default()
        };
        for cwd in [None, Some("web")] {
            let why = refused(caller.place(cwd));
            assert!(why.contains("more than one on this machine"), "{why}");
            assert!(why.contains(ASKS) && why.contains(shown(session)), "{why}");
        }
    }
}

#[test]
fn claude_code_always_has_to_say_it() {
    let desk = Desk::new();
    let caller = Caller {
        is_claude_code: true,
        ..desk.in_the_shop()
    };
    for cwd in [None, Some("web")] {
        let why = refused(caller.place(cwd));
        assert!(why.contains("an agent may work in one of its own"), "{why}");
        assert!(why.ends_with(ASKS), "{why}");
    }
}

#[test]
fn what_the_client_says_of_the_very_call_is_no_doubt() {
    let desk = Desk::new();
    let side = desk.side();
    let caller = Caller {
        said: Some(side.join("web")),
        ..desk.in_the_shop()
    };
    assert_eq!(placed(caller.place(None)), (side.clone(), String::new()));
    let web = (side.clone(), "web".to_string());
    assert_eq!(placed(caller.place(Some("web"))), web);
    let shop = (desk.shop.clone(), String::new());
    assert_eq!(placed(caller.place(Some(shown(&desk.shop)))), shop);
    let gone = Caller {
        said: Some(desk.top.join("gone")),
        ..desk.in_the_shop()
    };
    assert!(refused(gone.place(None)).starts_with("there is no folder"));
}

#[test]
fn an_absolute_path_may_start_in_the_home_folder() {
    let home = dirs::home_dir().unwrap();
    assert_eq!(absolute("~"), Some(home.clone()));
    assert_eq!(absolute("~/work/app"), Some(home.join("work/app")));
    for relative in ["~other/app", "app/~", "./app", "app"] {
        assert_eq!(absolute(relative), None, "{relative}");
    }
}

#[cfg(unix)]
#[test]
fn a_link_leads_to_the_checkout_it_is_in() {
    let desk = Desk::new();
    let link = desk.top.join("link");
    std::os::unix::fs::symlink(desk.shop.join("web"), &link).unwrap();
    let place = desk.in_the_shop().place(Some(shown(&link)));
    assert_eq!(placed(place), (desk.shop.clone(), "web".to_string()));
}

#[test]
fn an_answer_names_its_checkout_after_its_text() {
    let texts = |result: &ToolResult| -> Vec<String> {
        let texts = result.content.iter().map(|item| match item {
            ContentItem::Text { text } => text.clone(),
            other => panic!("{other:?}"),
        });
        texts.collect()
    };
    let mut place = CallFolder {
        folder: PathBuf::from("/work/shop/apps/web"),
        checkout: Some(PathBuf::from("/work/shop")),
    };
    let mut ran = ToolResult::with_structured("ok\n[exit 0]\n", json!({"exit": 0}));
    place.name_in(&mut ran);
    assert_eq!(
        texts(&ran),
        ["ok\n[exit 0]\n", "[checkout: /work/shop, in apps/web]"]
    );
    let fields = ran.structured_content.unwrap();
    assert_eq!(fields, json!({"exit": 0, "checkout": "/work/shop"}));

    place.folder = PathBuf::from("/work/shop");
    for checkout in [None, Some(place.folder.clone())] {
        place.checkout = checkout;
        let mut refused = ToolResult::error("check was not run: it is busy");
        place.name_in(&mut refused);
        assert_eq!(
            texts(&refused),
            ["check was not run: it is busy", "[checkout: /work/shop]"]
        );
        assert!(refused.is_error && refused.structured_content.is_none());
    }
}

#[test]
fn a_schema_asks_for_the_whole_path_whatever_it_said_before() {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "command": {"type": "string"},
            "cwd": {"type": "string", "maxLength": 4, "description": "relative to the root"},
        },
        "required": ["command"],
        "additionalProperties": false,
    });
    ask_for_it(&mut schema);
    ask_for_it(&mut schema);
    assert_eq!(schema["required"], json!(["command", "cwd"]));
    assert_eq!(schema["additionalProperties"], json!(false));
    let cwd = schema["properties"]["cwd"].as_object().unwrap();
    assert_eq!(cwd.len(), 2, "{cwd:?}");
    assert!(cwd["description"]
        .as_str()
        .unwrap()
        .contains("absolute path"));
    let mut bare = json!({"type": "object"});
    ask_for_it(&mut bare);
    assert_eq!(bare["required"], json!(["cwd"]));
    assert!(bare["properties"]["cwd"].is_object());
}

fn client(is_http_transport: bool) -> ContextStreamClient {
    ContextStreamClient::new(mcp_types::Config {
        api_url: "http://127.0.0.1:1".to_string(),
        is_http_transport,
        ..Default::default()
    })
}

async fn session_in(client: &ContextStreamClient, folder: &Path) -> SessionManager {
    let session = SessionManager::new(client.clone(), client.config().await);
    let folder = Some(folder.to_string_lossy().into_owned());
    session.initialize(None, None, folder, None).await;
    session
}

#[tokio::test]
async fn the_call_in_hand_is_placed_by_who_calls_and_from_where() {
    let desk = Desk::new();
    let client = client(false);
    let session = session_in(&client, &desk.shop).await;
    let here = || of_call(&client, &session, None);
    assert_eq!(here().await.unwrap().top(), desk.shop);
    let claude = Some("claude-code".to_string());
    let why = refused(run_with_client_name(claude, here()).await);
    assert!(why.contains("an agent may work in one of its own"), "{why}");

    let side = desk.side();
    let codex = Some("codex-mcp-client".to_string());
    let why = refused(run_with_client_name(codex.clone(), here()).await);
    assert!(why.contains("more than one on this machine"), "{why}");
    let from = run_from(Some(side.join("web")), run_with_client_name(codex, here()));
    assert_eq!(from.await.unwrap().top(), side);

    for cwd in [json!(7), json!({}), json!(true)] {
        let why = refused(of_call(&client, &session, Some(&cwd)).await);
        assert!(
            why.starts_with("`cwd` is no text") && why.ends_with(ASKS),
            "{why}"
        );
    }
    let named = json!({"command": "x", "cwd": side});
    let place = of_call(&client, &session, named_in(&named)).await;
    assert_eq!(place.unwrap().top(), side);
    assert_eq!(named_in(&json!({"cwd": null})), None);
}

#[tokio::test]
async fn a_server_elsewhere_looks_at_no_folder() {
    let desk = Desk::new();
    let client = client(true);
    let session = session_in(&client, &desk.shop).await;
    for cwd in [json!(desk.shop), json!("/nowhere")] {
        let why = refused(of_call(&client, &session, Some(&cwd)).await);
        assert_eq!(
            why,
            "it is about files on your machine, and this connection has none"
        );
    }
}

#[tokio::test]
async fn a_folder_where_contextstream_is_off_gets_the_one_line() {
    let desk = Desk::new();
    let client = client(false);
    let session = session_in(&client, &desk.shop).await;
    let other = repository(desk.top.join("other"));
    let kept = other.join(".contextstream");
    std::fs::create_dir(&kept).unwrap();
    std::fs::write(kept.join("config.json"), r#"{"active": false}"#).unwrap();
    let cwd = json!(other.join("web"));
    let off = of_call(&client, &session, Some(&cwd)).await;
    assert_eq!(off, Err(Unplaced::Off));
    let answer = ToolResult::error(Unplaced::Off.words("check"));
    assert!(
        matches!(&answer.content[..], [ContentItem::Text { text }] if text == OFF_FOLDER_REFUSAL),
        "{answer:?}"
    );
    assert!(answer.is_error);
}

#[tokio::test]
async fn a_checkout_beside_the_sessions_is_the_sessions_too() {
    let desk = Desk::new();
    let client = client(false);
    let side = desk.side();
    let other = repository(desk.top.join("other"));
    let loose = desk.top.join("loose");
    std::fs::create_dir(&loose).unwrap();
    let is_its = |session: PathBuf, folder: PathBuf| {
        let client = client.clone();
        async move {
            let session = session_in(&client, &session).await;
            is_the_sessions(&client, &session, &CallFolder::at(&folder).unwrap()).await
        }
    };
    assert!(is_its(desk.shop.clone(), side.join("web")).await);
    assert!(is_its(side.clone(), desk.shop.clone()).await);
    assert!(!is_its(desk.shop.clone(), other.clone()).await);
    assert!(!is_its(desk.top.clone(), desk.shop.clone()).await);
    assert!(is_its(loose.clone(), loose.clone()).await);
    assert!(!is_its(loose, other).await);
}
