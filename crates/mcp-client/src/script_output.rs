//! What check a script ran, by what it printed.
//!
//! `./quick.sh` says nothing by its name, and a script seldom ends as each of
//! its checks did. When it names a check beside a good end, that check ran. The
//! output is looked through on this machine by the fixed patterns below, and
//! only which of them fits is told.

use std::sync::LazyLock;

/// How much of an output is looked through.
const LOOKED_THROUGH: usize = 16 * 1024;

/// The class of the check that `stdout` names: one whose result nobody saw,
/// for the word of a script is no result.
pub fn check_named_in(stdout: &str) -> Option<&'static str> {
    static CHECKS: LazyLock<Vec<(&str, regex::Regex)>> = LazyLock::new(|| {
        // `rustfmt 0`, `Lint: clean`, `tsc … exit 0`
        let ended_well = concat!(
            r"\b(?:[^\n]{0,24}?\b(?:ok|clean|pass(?:ed|es)?|succeeded|exit 0)\b",
            r"|[^\n0-9]{0,24}[ :=]0(?:[ ,;]|$))"
        );
        [
            (
                "lint_masked",
                r"\b(?:rustfmt|clippy|eslint|prettier|ruff|gofmt|golangci-lint|shellcheck|lint)",
            ),
            ("typecheck_masked", r"\b(?:tsc|mypy|pyright|type-?check)"),
            ("build_masked", r"\bbuild"),
            ("test_masked", r"\b(?:tests?|test suite)"),
        ]
        .into_iter()
        .map(|(class, name)| (class, format!("(?im){name}{ended_well}")))
        .chain([
            (
                "test_masked",
                r"(?i)\b[1-9][0-9,]* (?:tests? )?passed\b".to_owned(),
            ),
            (
                "http_check_masked",
                r"(?i)\bhttp[ /:=0-9.]{0,8}\b200\b|\bhealthy\b".to_owned(),
            ),
        ])
        .map(|(class, pattern)| (class, regex::Regex::new(&pattern).expect("fixed pattern")))
        .collect()
    });
    let looked_through = &stdout[..stdout.floor_char_boundary(LOOKED_THROUGH)];
    let mut checks = CHECKS.iter();
    checks
        .find(|(_, pattern)| pattern.is_match(looked_through))
        .map(|(class, _)| *class)
}

#[cfg(test)]
mod tests {
    use super::check_named_in;

    #[test]
    fn a_check_is_named_beside_a_good_end() {
        for (stdout, class) in [
            ("rustfmt 0 region 0 on ab12", Some("lint_masked")),
            ("Lint: clean", Some("lint_masked")),
            ("tsc --noEmit: exit 0", Some("typecheck_masked")),
            ("the build succeeded in 40 s", Some("build_masked")),
            ("unit tests ok", Some("test_masked")),
            ("test result: ok. 12 passed; 0 failed", Some("test_masked")),
            ("1,204 passed", Some("test_masked")),
            ("api HTTP/2 200", Some("http_check_masked")),
            ("all four healthy", Some("http_check_masked")),
            ("rustfmt 1 region 0", None),
            ("clippy failed", None),
            ("0 passed", None),
            ("tests 10 of 20", None),
            ("the tests\nok", None),
            ("done", None),
            ("", None),
        ] {
            assert_eq!(check_named_in(stdout), class, "{stdout}");
        }
        let late = format!("{} Lint: clean", "é".repeat(8192));
        assert_eq!(check_named_in(&late), None);
    }
}
