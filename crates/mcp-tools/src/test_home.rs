//! A home of its own for each test binary of this crate.
//!
//! Before any test runs, the binary takes a new folder under the system's
//! temporary folder as `HOME` and `USERPROFILE`, so whatever a test writes
//! under its home (the installation state the first request writes, a
//! mapping, a cache) stays out of the home the run was started with. The
//! unit tests include this module under `cfg(test)`; an integration test
//! binary includes it by its path.

use std::io::Write;

/// The mark of a process whose home is a test home: its value is the home
/// the test binary took. A child process a test starts inherits it and
/// keeps the home the test gives it.
pub const TEST_HOME_MARK: &str = "CONTEXTSTREAM_TEST_HOME";

/// Takes the binary's home. It runs before `main`, while the process has one
/// thread, so no test reads the environment while it changes. A run that
/// cannot have a home of its own does not start: its tests would write the
/// user's home.
extern "C" fn take_a_test_home() {
    if std::env::var_os(TEST_HOME_MARK).is_some() {
        return;
    }
    let home = match tempfile::Builder::new()
        .prefix("contextstream-test-home-")
        .tempdir()
    {
        Ok(folder) => folder.keep(),
        Err(error) => {
            let _ = writeln!(
                std::io::stderr(),
                "the tests cannot have a temporary home of their own: {error}"
            );
            std::process::abort();
        }
    };
    std::env::set_var("HOME", &home);
    std::env::set_var("USERPROFILE", &home);
    std::env::set_var(TEST_HOME_MARK, &home);
}

/// [`take_a_test_home`], run by the loader before `main`.
#[used]
#[cfg_attr(
    any(target_os = "linux", target_os = "android", target_os = "freebsd"),
    link_section = ".init_array"
)]
#[cfg_attr(target_vendor = "apple", link_section = "__DATA,__mod_init_func")]
#[cfg_attr(windows, link_section = ".CRT$XCU")]
static TAKE_A_TEST_HOME: extern "C" fn() = take_a_test_home;

/// Every run of the binary says whether it took its home: `HOME` and
/// `USERPROFILE` are the folder the mark names, a `contextstream-test-home-`
/// folder under the system's temporary folder. A hook the linker dropped, a
/// platform it does not run on, or a mark left in the shell fails here.
#[test]
fn the_test_binary_runs_under_a_home_of_its_own() {
    let mark = std::env::var_os(TEST_HOME_MARK).expect("the test binary took no home of its own");
    assert_eq!(std::env::var_os("HOME").as_ref(), Some(&mark));
    assert_eq!(std::env::var_os("USERPROFILE").as_ref(), Some(&mark));
    let canonical =
        |path: &std::path::Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home = std::path::PathBuf::from(&mark);
    assert!(
        canonical(&home).starts_with(canonical(&std::env::temp_dir())),
        "{}",
        home.display()
    );
    assert!(
        home.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("contextstream-test-home-")),
        "{}",
        home.display()
    );
}
