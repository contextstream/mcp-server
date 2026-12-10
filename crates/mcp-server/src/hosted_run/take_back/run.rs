//! The flow of `run --tests-here`: read the line, make the call (once more when what came back was
//! broken), then run the executables.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Run `command`, a `cargo test` line, with its tests compiled remotely and run here.
pub(super) async fn tests_here(tool: Option<String>, command: String, verbose: bool) -> i32 {
    let _ = (tool, verbose);
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    super::here_as_typed(&command, &cwd, "take-back is not built yet".to_string(), false)
}

/// The root of the checkout `cwd` is in, as git names it: the root the snapshot is taken from.
fn checkout_root(cwd: &Path) -> Option<PathBuf> {
    let _ = cwd;
    None
}

/// The folder of a package, `package` being relative to the checkout's root.
fn package_folder(root: &Path, package: &str) -> PathBuf {
    let _ = package;
    root.to_path_buf()
}

/// The last line: how long the build took on the service, and the tests here.
fn last_line(built: Option<f64>, ran: Duration) -> String {
    let _ = (built, ran);
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_line_names_both_halves() {
        assert_eq!(
            last_line(Some(175.04), Duration::from_millis(208_300)),
            "[built remotely: 175.0 s; ran here: 208.3 s]"
        );
        assert_eq!(
            last_line(None, Duration::from_secs(2)),
            "[built remotely; ran here: 2.0 s]"
        );
    }

    #[test]
    fn a_package_folder_is_in_the_checkout_and_the_root_is_where_git_says() {
        let root = Path::new("/w/repo");
        assert_eq!(package_folder(root, ""), root);
        assert_eq!(
            package_folder(root, "crates/api"),
            Path::new("/w/repo/crates/api")
        );
        let repo = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo.path())
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::create_dir_all(repo.path().join("crates/api")).unwrap();
        let real = std::fs::canonicalize(repo.path()).unwrap();
        assert_eq!(checkout_root(&repo.path().join("crates/api")), Some(real));
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(checkout_root(outside.path()), None);
    }
}
