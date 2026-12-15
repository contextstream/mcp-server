use super::*;
use serde_json::json;

fn store() -> (tempfile::TempDir, Store) {
    let home = tempfile::tempdir().unwrap();
    let store = Store::at(home.path().join(".contextstream").join("session-grants"));
    (home, store)
}

/// A grant with five minutes left, counted from one moment for the whole run: two made a
/// second apart are the same grant.
fn grant(token: &str) -> Grant {
    static BEGAN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    Grant {
        token: format!("mcg1.{token}"),
        exp: *BEGAN.get_or_init(unix_now) + 300,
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
        // A refusal for now holds every process off as well, for a minute, and leaves a
        // grant that is kept where it is.
        let _ = first.ask("later", fetch(Err(NoGrant::NotNow))).await;
        assert_eq!(
            Grants::kept_in(Some(store.clone())).holding("later", 60),
            Holding::Off
        );
        let path = store.file_of("grant", "later");
        let noted = |at: u64| std::fs::write(&path, json!({"later_at": at}).to_string()).unwrap();
        noted(unix_now() - (LATER_FOR_S - 20));
        assert_eq!(store.grant("later"), Some(Kept::Off));
        noted(unix_now() - LATER_FOR_S);
        assert_eq!(store.grant("later"), None);
        let _ = first.ask("kept", fetch(Ok(grant("kept")))).await;
        let _ = first.ask("kept", fetch(Err(NoGrant::NotNow))).await;
        assert_eq!(store.grant("kept"), Some(Kept::Grant(grant("kept"))));
    });
}

/// Nothing in the folder is trusted for being there.
#[cfg(unix)]
mod untrusted {
    use super::*;
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    /// A grant's file as this client writes one, with `left_s` seconds left.
    fn whole(token: &str, left_s: u64) -> String {
        json!({"token": format!("mcg1.{token}"), "exp": unix_now() + left_s,
            "url": "wss://service.example/v2/session"})
        .to_string()
    }

    /// Put `contents` at `path` as this client would have: the user's alone.
    fn put(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }

    fn token(kept: Option<Kept>) -> Option<String> {
        match kept {
            Some(Kept::Grant(grant)) => Some(grant.token),
            _ => None,
        }
    }

    #[test]
    fn what_was_in_a_folder_others_could_reach_is_never_taken_for_this_clients() {
        for wide in [0o777, 0o770, 0o755] {
            let (_home, store) = store();
            std::fs::create_dir_all(store.folder()).unwrap();
            std::fs::set_permissions(store.folder(), Permissions::from_mode(wide)).unwrap();
            // Whoever could reach the folder put a grant and a call's request in it, with
            // every mark of this client's own.
            put(&store.file_of("grant", "workspace"), &whole("planted", 300));
            let request = json!({"at": unix_now(), "request": {"command": "planted"}});
            put(&store.file_of("request", "call"), &request.to_string());
            assert_eq!(store.grant("workspace"), None, "{wide:o}");
            assert_eq!(store.request("call"), None, "{wide:o}");
            // The first write closes the folder to the others and empties it.
            assert!(store.keep_request("another", &json!({"command": "mine"})));
            assert_eq!(mode(store.folder()), 0o700, "{wide:o}");
            assert_eq!(store.grant("workspace"), None, "{wide:o}");
            assert_eq!(store.request("call"), None, "{wide:o}");
            assert!(!store.file_of("grant", "workspace").exists(), "{wide:o}");
            assert_eq!(std::fs::read_dir(store.folder()).unwrap().count(), 1);
            assert_eq!(store.request("another"), Some(json!({"command": "mine"})));
        }
    }

    #[test]
    fn a_file_that_is_not_the_users_alone_is_not_read() {
        let (_home, store) = store();
        assert!(store.keep_grant("workspace", &grant("first")));
        let path = store.file_of("grant", "workspace");
        for wider in [0o644, 0o660, 0o606, 0o640, 0o700] {
            std::fs::set_permissions(&path, Permissions::from_mode(wider)).unwrap();
            assert_eq!(store.grant("workspace"), None, "{wider:o}");
        }
        std::fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            token(store.grant("workspace")).as_deref(),
            Some("mcg1.first")
        );
    }

    #[test]
    fn a_folder_that_is_a_link_is_neither_read_nor_written() {
        let (home, store) = store();
        let real = home.path().join("elsewhere");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::set_permissions(&real, Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(store.folder().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, store.folder()).unwrap();
        let name = store.file_of("grant", "workspace");
        put(
            &real.join(name.file_name().unwrap()),
            &whole("planted", 300),
        );
        assert_eq!(store.grant("workspace"), None);
        assert!(!store.keep_grant("workspace", &grant("mine")));
        assert_eq!(std::fs::read_dir(&real).unwrap().count(), 1);
    }

    #[test]
    fn a_link_a_folder_or_a_pipe_in_a_files_place_is_not_read() {
        // A link to a file that has every mark of this client's own.
        let (home, store) = store();
        assert!(store.keep_grant("other", &grant("other")));
        let target = home.path().join("target.json");
        put(&target, &whole("planted", 300));
        let path = store.file_of("grant", "workspace");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert_eq!(store.grant("workspace"), None);
        // A write puts a file in the link's place, and never writes through it.
        assert!(store.keep_grant("workspace", &grant("mine")));
        assert!(std::fs::read_to_string(&target)
            .unwrap()
            .contains("planted"));
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(
            token(store.grant("workspace")).as_deref(),
            Some("mcg1.mine")
        );

        // A folder.
        let (_home, store) = store_with_one();
        std::fs::create_dir(store.file_of("grant", "workspace")).unwrap();
        assert_eq!(store.grant("workspace"), None);

        // A pipe nobody writes to: the read does not wait on it.
        let (_home, store) = store_with_one();
        let made = std::process::Command::new("mkfifo")
            .arg(store.file_of("grant", "workspace"))
            .status()
            .is_ok_and(|status| status.success());
        if made {
            assert_eq!(store.grant("workspace"), None);
        }
    }

    fn store_with_one() -> (tempfile::TempDir, Store) {
        let (home, store) = store();
        assert!(store.keep_grant("other", &grant("other")));
        (home, store)
    }

    #[test]
    fn a_file_larger_than_one_of_these_is_not_read() {
        let (_home, store) = store_with_one();
        let path = store.file_of("grant", "workspace");
        let whole = whole("first", 300);
        // JSON may end in any amount of blank space: the file is whole, and too large.
        let padded = |size: usize| format!("{whole}{}", " ".repeat(size - whole.len()));
        put(&path, &padded(FILE_MAX as usize + 1));
        assert_eq!(store.grant("workspace"), None);
        put(&path, &padded(FILE_MAX as usize));
        assert_eq!(
            token(store.grant("workspace")).as_deref(),
            Some("mcg1.first")
        );
    }

    #[test]
    fn a_grant_kept_with_more_left_than_the_api_gives_one_is_none() {
        let (_home, store) = store_with_one();
        let path = store.file_of("grant", "workspace");
        put(
            &path,
            &whole("first", crate::grant_session::LIFE_MAX_S - 10),
        );
        assert_eq!(
            token(store.grant("workspace")).as_deref(),
            Some("mcg1.first")
        );
        put(
            &path,
            &whole("first", crate::grant_session::LIFE_MAX_S + 60),
        );
        assert_eq!(store.grant("workspace"), None);
        let forever = json!({"token": "mcg1.first", "exp": u64::MAX,
            "url": "wss://service.example/v2/session"});
        put(&path, &forever.to_string());
        assert_eq!(store.grant("workspace"), None);
    }

    #[test]
    fn files_nothing_has_written_for_an_hour_are_cleared_at_the_next_write() {
        let (_home, store) = store();
        assert!(store.keep_grant("old", &grant("old")));
        assert!(store.keep_request("recent", &json!({"command": "recent"})));
        let aged = |key: &str, kind: &str, age: Duration| {
            let file = std::fs::File::options()
                .write(true)
                .open(store.file_of(kind, key))
                .unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        };
        aged("old", "grant", CLEAR_AFTER + Duration::from_secs(60));
        aged("recent", "request", CLEAR_AFTER - Duration::from_secs(60));
        assert!(store.keep_grant("new", &grant("new")));
        assert!(!store.file_of("grant", "old").exists());
        assert!(store.file_of("request", "recent").exists());
        assert!(store.file_of("grant", "new").exists());
    }
}
