use super::*;
use serde_json::json;

fn store() -> (tempfile::TempDir, Store) {
    let home = tempfile::tempdir().unwrap();
    let store = Store::at(home.path().join(".contextstream").join("session-grants"));
    (home, store)
}

fn grant(token: &str) -> Grant {
    Grant {
        token: format!("mcg1.{token}"),
        exp: unix_now() + 300,
        url: "wss://service.example/v2/session".to_string(),
    }
}

#[test]
fn a_grant_and_a_request_kept_are_read_back_and_nothing_kept_is_a_miss() {
    let (_home, store) = store();
    assert_eq!(store.grant("workspace"), None);
    assert_eq!(store.request("call"), None);
    assert!(store.keep_grant("workspace", &grant("first")));
    assert!(store.keep_request("call", &json!({"command": "cargo test"})));
    assert_eq!(store.grant("workspace"), Some(Kept::Grant(grant("first"))));
    assert_eq!(
        store.request("call"),
        Some(json!({"command": "cargo test"}))
    );
    // Each is kept under its own name.
    assert_eq!(store.grant("another"), None);
    assert_eq!(store.request("workspace"), None);
}

#[cfg(unix)]
#[test]
fn the_folder_and_its_files_are_the_users_alone() {
    use std::os::unix::fs::PermissionsExt;
    let (_home, store) = store();
    assert!(store.keep_grant("workspace", &grant("first")));
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(store.folder()), 0o700);
    assert_eq!(mode(&store.file_of("grant", "workspace")), 0o600);
    // Nothing is left beside the file: it was renamed into its place.
    assert_eq!(std::fs::read_dir(store.folder()).unwrap().count(), 1);

    // A folder others can reach is not read, and the next write narrows it.
    std::fs::set_permissions(store.folder(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(store.grant("workspace"), None);
    assert!(store.keep_grant("workspace", &grant("second")));
    assert_eq!(mode(store.folder()), 0o700);
    assert_eq!(store.grant("workspace"), Some(Kept::Grant(grant("second"))));
}

#[test]
fn a_damaged_file_is_a_miss_and_is_written_over() {
    let (_home, store) = store();
    assert!(store.keep_grant("workspace", &grant("first")));
    assert!(store.keep_request("call", &json!({"command": "cargo test"})));
    for (kind, key) in [("grant", "workspace"), ("request", "call")] {
        let whole = std::fs::read(store.file_of(kind, key)).unwrap();
        for damaged in [
            &whole[..whole.len() / 2],
            b"",
            b"null",
            b"[1, 2]",
            b"\xff\xfe",
        ] {
            std::fs::write(store.file_of(kind, key), damaged).unwrap();
            assert_eq!(store.grant("workspace").filter(|_| kind == "grant"), None);
            assert_eq!(store.request("call").filter(|_| kind == "request"), None);
        }
    }
    // What is no grant by its form, or goes to an address a call may not, is none either.
    let path = store.file_of("grant", "workspace");
    let bad = json!({"token": "mct_one", "exp": unix_now() + 300, "url": "wss://service.example/v2/session"});
    std::fs::write(&path, bad.to_string()).unwrap();
    assert_eq!(store.grant("workspace"), None);
    let bad = json!({"token": "mcg1.a", "exp": unix_now() + 300, "url": "ws://service.example/v2/session"});
    std::fs::write(&path, bad.to_string()).unwrap();
    assert_eq!(store.grant("workspace"), None);
    // A file too large to be one of these is not read.
    std::fs::write(&path, vec![b' '; (FILE_MAX + 1) as usize]).unwrap();
    assert_eq!(store.grant("workspace"), None);
    assert!(store.keep_grant("workspace", &grant("second")));
    assert_eq!(store.grant("workspace"), Some(Kept::Grant(grant("second"))));
}

#[test]
fn the_note_that_there_is_no_grant_lasts_ten_minutes_and_a_request_a_quarter_of_an_hour() {
    let (_home, store) = store();
    assert!(store.keep_off("workspace"));
    assert_eq!(store.grant("workspace"), Some(Kept::Off));
    let path = store.file_of("grant", "workspace");
    let noted = |at: u64| std::fs::write(&path, json!({"off_at": at}).to_string()).unwrap();
    noted(unix_now() - (OFF_FOR_S - 30));
    assert_eq!(store.grant("workspace"), Some(Kept::Off));
    noted(unix_now() - OFF_FOR_S);
    assert_eq!(store.grant("workspace"), None);
    // A note from a clock that was ahead holds nothing off.
    noted(unix_now() + 3600);
    assert_eq!(store.grant("workspace"), None);

    let path = store.file_of("request", "call");
    assert!(store.keep_request("call", &json!({"command": "cargo test"})));
    let made = |at: u64| {
        let file = json!({"at": at, "request": {"command": "cargo test"}});
        std::fs::write(&path, file.to_string()).unwrap()
    };
    made(unix_now() - (REQUEST_FOR_S - 30));
    assert!(store.request("call").is_some());
    made(unix_now() - REQUEST_FOR_S);
    assert_eq!(store.request("call"), None);
    made(unix_now() + 3600);
    assert_eq!(store.request("call"), None);
}

#[test]
fn a_grant_is_forgotten_only_by_its_own_token() {
    let (_home, store) = store();
    assert!(store.keep_grant("workspace", &grant("second")));
    // Another process put a new grant in the place of the one that is over.
    store.forget_grant("workspace", "mcg1.first");
    assert_eq!(store.grant("workspace"), Some(Kept::Grant(grant("second"))));
    store.forget_grant("workspace", "mcg1.second");
    assert_eq!(store.grant("workspace"), None);
}

#[test]
fn grants_kept_on_disk_are_on_hand_for_another_process_and_dropped_there_too() {
    use crate::grant_session::{Grants, Holding, NoGrant};
    use std::sync::Arc;
    let (_home, store) = store();
    let fetch = |answer: Result<Grant, NoGrant>| -> crate::grant_session::Fetch {
        Arc::new(move || {
            let answer = answer.clone();
            Box::pin(async move { answer })
        })
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        // One process asks; another, which holds nothing itself, finds the grant.
        let first = Arc::new(Grants::kept_in(Some(store.clone())));
        let asked = first.ask("workspace", fetch(Ok(grant("first")))).await;
        assert_eq!(asked, Ok(grant("first")));
        let second = Grants::kept_in(Some(store.clone()));
        assert_eq!(
            second.holding("workspace", 60),
            Holding::Grant(grant("first"))
        );
        // With less left than is asked for, it is not on hand.
        assert_eq!(second.holding("workspace", 301), Holding::Nothing);
        // Over in one process: gone for the next.
        second.over("mcg1.first");
        assert_eq!(
            Grants::kept_in(Some(store.clone())).holding("workspace", 60),
            Holding::Nothing
        );

        // The API's word that there is no grant, and a grant that did not work, hold every
        // process off.
        let _ = first.ask("off", fetch(Err(NoGrant::Off))).await;
        assert_eq!(
            Grants::kept_in(Some(store.clone())).holding("off", 60),
            Holding::Off
        );
        let _ = first.ask("refused", fetch(Ok(grant("refused")))).await;
        first.failed("mcg1.refused");
        assert_eq!(
            Grants::kept_in(Some(store.clone())).holding("refused", 60),
            Holding::Off
        );
        // A refusal for now is not kept.
        let _ = first.ask("later", fetch(Err(NoGrant::NotNow))).await;
        assert_eq!(
            Grants::kept_in(Some(store.clone())).holding("later", 60),
            Holding::Nothing
        );
    });
}
