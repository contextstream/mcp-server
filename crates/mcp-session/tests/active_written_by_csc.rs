//! The machine's list file as ContextCode (csc) writes it must be read here
//! exactly as csc meant it: both programs change the same
//! `~/.contextstream/active.json`. The files are csc's own recorded output
//! (`testing/on-off-by-folder/written-by-csc/SOURCE.md`).

use mcp_session::active::{read_active_file, ActiveFile, ActiveSetting, ActiveState};
use std::path::PathBuf;

fn recorded(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testing/on-off-by-folder/written-by-csc")
        .join(name)
}

fn read(name: &str) -> ActiveFile {
    read_active_file(&recorded(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

#[test]
fn every_file_csc_writes_is_read_without_an_error() {
    let dir = recorded("");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("the recorded files")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json"))
        .collect();
    names.sort();
    assert_eq!(names.len(), 10, "{names:?}");
    for name in &names {
        let file = read(name);
        assert_eq!(file.version, 1, "{name}");
        for entry in &file.folders {
            // Each entry names a folder or a pattern, never both or neither.
            assert!(
                entry.path.is_some() != entry.glob.is_some(),
                "{name}: {entry:?}"
            );
        }
    }
}

#[test]
fn an_entry_csc_writes_means_here_what_it_means_there() {
    let on = read("after-on-under-projects.json");
    assert_eq!(on.active, Some(ActiveSetting::Projects));
    assert_eq!(on.folders.len(), 1);
    assert_eq!(
        on.folders[0].path.as_deref(),
        Some("/srv/contextcode-golden/work/acme")
    );
    assert_eq!(on.folders[0].state, ActiveState::On);

    let pattern = read("after-off-pattern.json");
    assert_eq!(pattern.active, None);
    assert_eq!(pattern.folders[0].glob.as_deref(), Some("~/clients/**"));
    assert_eq!(pattern.folders[0].state, ActiveState::Off);
}

#[test]
fn keys_this_reader_does_not_know_do_not_make_the_list_unreadable() {
    // An unreadable list turns ContextStream off everywhere, so a key one
    // program adds must never be an error in the other.
    let file = read("rewrite-keeps-unknown-keys.json");
    assert_eq!(file.active, Some(ActiveSetting::Projects));
    assert_eq!(file.folders.len(), 2);
    assert!(file
        .folders
        .iter()
        .all(|entry| entry.state == ActiveState::Off));
}

#[test]
fn keys_csc_keeps_inside_an_entry_are_kept_here_and_written_back() {
    // csc keeps another program's keys when it replaces an entry; this
    // reader must hold them too, so a rewrite here does not drop them.
    let file = read("replace-keeps-entry-keys.json");
    assert_eq!(file.folders.len(), 2);
    let by_path = &file.folders[0];
    assert_eq!(by_path.state, ActiveState::Off);
    assert_eq!(by_path.extra["note"], "client <A> & co");
    assert!(by_path.extra["seen"].is_array());
    let by_pattern = &file.folders[1];
    assert_eq!(by_pattern.glob.as_deref(), Some("~/clients/**"));
    assert_eq!(by_pattern.extra["why"], "pattern");

    let written = serde_json::to_value(&file).expect("the list as JSON");
    let recorded: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(recorded("replace-keeps-entry-keys.json")).expect("the file"),
    )
    .expect("recorded JSON");
    assert_eq!(written, recorded);
}
