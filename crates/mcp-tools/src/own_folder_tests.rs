//! The folder this process runs in stands for the caller's where a call names
//! none, but not on a hosted gateway. `mcp_client::own_folder` is the one
//! place that knows, so nothing that serves tools asks the system itself.
//! mcp-server's `hosted_server_keeps_its_folder` calls every tool of a gateway.

use std::path::{Path, PathBuf};

fn sources(folder: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).expect("a folder").flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            sources(&path, out);
        } else if name.ends_with(".rs") && !name.ends_with("tests.rs") {
            out.push(path);
        }
    }
}

#[test]
fn tools_ask_one_place_for_the_folder_of_the_process() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = vec![crates.join("mcp-server/src/server.rs")];
    sources(&crates.join("mcp-tools/src"), &mut files);
    sources(&crates.join("mcp-server/src/transport"), &mut files);
    assert!(files.len() > 50, "{files:?}");
    for file in files {
        let text = std::fs::read_to_string(&file).expect("a source");
        for (at, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            assert!(
                !code.contains("current_dir()"),
                "{}:{}: ask mcp_client::own_folder, which knows none on a hosted gateway",
                file.display(),
                at + 1
            );
        }
    }
}
