//! Which lines `run --tests-here` takes: one `cargo test`, its words read as the shell reads them.

/// What take-back adds to cargo's arguments: compile only, and say what was built.
pub(super) const ADDED: &str = "--no-run --message-format=json-render-diagnostics";
/// Cargo's word for "compile the tests and run none": typed, the executables come back and stay.
pub(super) const NO_RUN: &str = "--no-run";

/// A line that is one `cargo test`, taken apart.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TestLine {
    /// What the service runs: the line up to its first `--`, as typed, and [`ADDED`]. The same
    /// with a [`NO_RUN`] in the line and without: what is built is the same.
    pub remote: String,
    /// The `NAME=value` words before `cargo`: the executables run with them, as under cargo.
    pub assignments: Vec<(String, String)>,
    /// The words after the first `--`: each executable's own arguments.
    pub test_args: Vec<String>,
    /// `--no-fail-fast` is among cargo's arguments: every executable runs, whatever the one before
    /// it did.
    pub no_fail_fast: bool,
    /// [`NO_RUN`] is among cargo's arguments: the executables come back and none is run.
    pub no_run: bool,
}

/// Why a line is not taken, when it is not one simple command whose words the shell takes as they
/// are written.
const NOT_PLAIN: &str = "take-back takes a line that is one plain `cargo test`: no pipe, \
                         redirection, substitution, variable, glob or second command";
/// Why a line is not taken, when its command is not `cargo test`.
const NOT_CARGO_TEST: &str = "take-back takes a line that is one `cargo test`";

impl TestLine {
    /// Read `line`, or say in a few words why take-back does not take it.
    pub fn read(line: &str) -> Result<Self, String> {
        // The service refuses these anywhere in a line it takes back from, quoted or not.
        if line.contains('`') || line.contains("$(") || line.contains('\n') {
            return Err(NOT_PLAIN.to_string());
        }
        let words = words(line).ok_or(NOT_PLAIN)?;
        // Nor does it take a word that is only operators, even quoted (`--test '|'`).
        if words.iter().any(|word| only_operators(&word.text)) {
            return Err(NOT_PLAIN.to_string());
        }
        let first = words
            .iter()
            .take_while(|word| word.assignment().is_some())
            .count();
        let assignments = words[..first].iter().filter_map(Word::assignment).collect();
        let mut rest = words[first..].iter();
        if rest.next().is_none_or(|word| word.text != "cargo") {
            return Err(NOT_CARGO_TEST.to_string());
        }
        let mut next = rest.next();
        // `cargo +toolchain test`.
        if next.is_some_and(|word| word.text.len() > 1 && word.text.starts_with('+')) {
            next = rest.next();
        }
        if next.is_none_or(|word| word.text != "test") {
            return Err(NOT_CARGO_TEST.to_string());
        }
        let rest: Vec<&Word> = rest.collect();
        // Quoted or not, `--` is the same word to cargo.
        let split = rest.iter().position(|word| word.text == "--");
        let (cargo, tests) = match split {
            Some(at) => (&rest[..at], &rest[at + 1..]),
            None => (&rest[..], &rest[rest.len()..]),
        };
        if cargo.iter().any(|word| says_its_format(&word.text)) {
            return Err(
                "the line already has --message-format, which take-back adds itself".to_string(),
            );
        }
        if cargo.iter().any(|word| word.text == "--doc") {
            return Err("take-back does not take doctests back (--doc)".to_string());
        }
        // Cut between words, never by the blanks: a word may end with one of its own (`a\ `).
        let mut remote = String::new();
        let (mut from, mut end) = (words[0].start, words[words.len() - rest.len() - 1].end);
        for word in cargo {
            if word.text == NO_RUN {
                remote.push_str(&line[from..end]);
                from = word.end;
            }
            end = word.end;
        }
        remote.push_str(&line[from..end]);
        Ok(Self {
            remote: format!("{remote} {ADDED}"),
            assignments,
            test_args: tests.iter().map(|word| word.text.clone()).collect(),
            no_fail_fast: cargo.iter().any(|word| word.text == "--no-fail-fast"),
            no_run: cargo.iter().any(|word| word.text == NO_RUN),
        })
    }
}

/// Whether `word` is made of the shell's operators alone (`;`, `&`, `|`, `<`, `>`, `(`, `)`).
fn only_operators(word: &str) -> bool {
    !word.is_empty() && word.chars().all(|ch| ";&|<>()".contains(ch))
}

/// Whether `word` tells cargo how to print its messages, which take-back does itself.
fn says_its_format(word: &str) -> bool {
    word == "--message-format" || word.starts_with("--message-format=")
}

/// A word of the line: its text as the program gets it, where it starts and ends in the line, and
/// how many of its first bytes were written bare, before any quote or escape (a `NAME=` is an
/// assignment only when it is bare).
struct Word {
    text: String,
    start: usize,
    end: usize,
    bare: usize,
    quoted: bool,
}

impl Word {
    fn at(start: usize) -> Self {
        Self {
            text: String::new(),
            start,
            end: start,
            bare: 0,
            quoted: false,
        }
    }

    fn push(&mut self, ch: char) {
        self.text.push(ch);
        if !self.quoted {
            self.bare = self.text.len();
        }
    }

    fn push_quoted(&mut self, ch: char) {
        self.quoted = true;
        self.text.push(ch);
    }

    /// `NAME=value`, its name and `=` written bare: the shell sets it for the command.
    fn assignment(&self) -> Option<(String, String)> {
        let (name, value) = self.text.split_once('=')?;
        let plain = name.len() < self.bare
            && name
                .bytes()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        plain.then(|| (name.to_string(), value.to_string()))
    }
}

/// What the shell reads as more than a letter of a word when it is not quoted: operators,
/// redirections, substitutions, variables, globs, braces, a home folder, a comment.
const SPECIAL: &[char] = &[
    '|', '&', ';', '<', '>', '(', ')', '$', '`', '*', '?', '[', ']', '{', '}', '~', '#', '!', '\r',
];

/// The words of `line` when it is one simple command whose words the shell takes as they are
/// written, quotes and escapes aside. `None` for anything else, an unclosed quote included.
fn words(line: &str) -> Option<Vec<Word>> {
    let mut words = Vec::new();
    let mut word: Option<Word> = None;
    let ended = |word: Option<Word>, end: usize| word.map(|word| Word { end, ..word });
    let mut chars = line.char_indices();
    while let Some((at, ch)) = chars.next() {
        match ch {
            ' ' | '\t' => words.extend(ended(word.take(), at)),
            '\'' => {
                let word = word.get_or_insert_with(|| Word::at(at));
                word.quoted = true;
                loop {
                    match chars.next()?.1 {
                        '\'' => break,
                        inner => word.push_quoted(inner),
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_with(|| Word::at(at));
                word.quoted = true;
                loop {
                    match chars.next()?.1 {
                        '"' => break,
                        '$' | '`' | '\\' | '!' => return None,
                        inner => word.push_quoted(inner),
                    }
                }
            }
            '\\' => {
                let (_, escaped) = chars.next()?;
                word.get_or_insert_with(|| Word::at(at))
                    .push_quoted(escaped);
            }
            _ if SPECIAL.contains(&ch) => return None,
            _ => word.get_or_insert_with(|| Word::at(at)).push(ch),
        }
    }
    words.extend(ended(word, line.len()));
    Some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken(line: &str) -> TestLine {
        TestLine::read(line).unwrap_or_else(|why| panic!("{line:?} was not taken: {why}"))
    }

    #[test]
    fn a_plain_cargo_test_is_sent_with_the_two_flags_and_no_test_arguments() {
        assert_eq!(
            taken("cargo test"),
            TestLine {
                remote: format!("cargo test {ADDED}"),
                assignments: Vec::new(),
                test_args: Vec::new(),
                no_fail_fast: false,
                no_run: false,
            }
        );
        assert_eq!(
            taken("  cargo test -p api  ").remote,
            format!("cargo test -p api {ADDED}")
        );
    }

    #[test]
    fn the_line_is_split_at_its_first_double_dash_and_read_as_the_shell_reads_it() {
        let line = taken(
            r#"RUST_LOG=debug A="x y" cargo +nightly test -p api --features 'a -- b' -- --exact 'one two' --nocapture -- three"#,
        );
        assert_eq!(
            line.remote,
            format!(
                r#"RUST_LOG=debug A="x y" cargo +nightly test -p api --features 'a -- b' {ADDED}"#
            )
        );
        assert_eq!(
            line.assignments,
            [
                ("RUST_LOG".to_string(), "debug".to_string()),
                ("A".to_string(), "x y".to_string())
            ]
        );
        assert_eq!(
            line.test_args,
            ["--exact", "one two", "--nocapture", "--", "three"]
        );
        assert!(!line.no_fail_fast);
        // Cargo's own --no-fail-fast counts; the tests' is theirs.
        assert!(taken("cargo test --no-fail-fast -p api").no_fail_fast);
        assert!(!taken("cargo test -p api -- --no-fail-fast").no_fail_fast);
        // After the split, a flag take-back adds is the tests' own.
        let line = taken("cargo test -- --no-run");
        assert_eq!(
            (&line.test_args[..], line.no_run),
            (&["--no-run".to_string()][..], false)
        );
        // A split with nothing after it.
        let line = taken("cargo test -p api --");
        assert_eq!(line.remote, format!("cargo test -p api {ADDED}"));
        assert!(line.test_args.is_empty());
        // A word may end with a blank that is its own.
        let blank = taken(r"  cargo test -p a\  -- b\  ");
        assert_eq!(blank.remote, format!(r"cargo test -p a\  {ADDED}"));
        assert_eq!(blank.test_args, ["b "]);
        // An escaped space, and a quoted `--` that is a split all the same.
        assert_eq!(taken(r"cargo test -- a\ b").test_args, ["a b"]);
        // Globs and operators inside a quoted value are cargo's to read, as the service takes them.
        let globs = taken(
            r#"RUSTFLAGS="-D warnings" cargo test --locked -p 'api*' --test '*_contract' --test 'a|b'"#,
        );
        assert_eq!(
            globs.remote,
            format!(
                r#"RUSTFLAGS="-D warnings" cargo test --locked -p 'api*' --test '*_contract' --test 'a|b' {ADDED}"#
            )
        );
        let quoted = taken("cargo test -p api '--' one");
        assert_eq!(quoted.remote, format!("cargo test -p api {ADDED}"));
        assert_eq!(quoted.test_args, ["one"]);
    }

    #[test]
    fn a_line_that_is_not_one_plain_cargo_test_is_not_taken() {
        for line in [
            "",
            "cargo",
            "cargo build",
            "cargo +nightly build",
            "cargo --locked test",
            "npm test",
            "cargotest",
            "'A=b' cargo test",
            "A+=b cargo test",
            "env A=b cargo test",
            "cargo test | tail -5",
            "cargo test 2>&1",
            "cargo test > out.txt",
            "cargo test && echo done",
            "cargo test; echo done",
            "cargo test &",
            "cargo test -p $PKG",
            "cargo test -- \"$X\"",
            "cargo test -- `x`",
            "cargo test -- $(x)",
            "cargo test -- 'unclosed",
            "cargo test -- *",
            "(cargo test)",
            "cargo test # a note",
            "cargo test -- ~/x",
            "cargo test -p api\ncargo test",
            // The service refuses these anywhere in the line, quoted or not.
            "cargo test -- 'a$(b)'",
            "cargo test -- 'a`b'",
            "cargo test -- 'one\ntwo'",
            "cargo test -p x --test '|'",
            "cargo test -p x --test '()'",
            "cargo test -p x -- ';'",
            // A folder before it (the call's folder says where), a tail after it.
            "cd crates/x && cargo test",
            "cargo test 2>&1 | tail -40",
            "cargo nextest run",
            "cargo check && cargo test",
        ] {
            assert!(TestLine::read(line).is_err(), "{line:?} was taken");
        }
    }

    /// What is built is the same whether the tests are to run or not, so the service is sent the
    /// same line: it is as warm for the one as for the other.
    #[test]
    fn with_no_run_the_service_is_sent_the_line_it_is_sent_without() {
        for (line, without) in [
            ("cargo test --no-run", "cargo test"),
            ("cargo test --no-run -p api", "cargo test -p api"),
            ("cargo test -p api --no-run", "cargo test -p api"),
            (
                "cargo test -p api  --no-run  --lib",
                "cargo test -p api  --lib",
            ),
            (
                "cargo test -p api '--no-run' --lib",
                "cargo test -p api --lib",
            ),
            (
                "cargo test -p api --no-run -- --exact one",
                "cargo test -p api",
            ),
            ("cargo test --no-run -p api --no-run", "cargo test -p api"),
            ("cargo test --no-run --no-run", "cargo test"),
            (
                r"cargo test --test a\  --no-run -p b\ ",
                r"cargo test --test a\  -p b\ ",
            ),
            (
                "A=ü cargo +nightly test --no-run -p 'ä'",
                "A=ü cargo +nightly test -p 'ä'",
            ),
        ] {
            let taken = taken(line);
            assert!(taken.no_run, "{line}");
            assert_eq!(taken.remote, format!("{without} {ADDED}"), "{line}");
        }
        // As an option's value, or as part of a word, it is not cargo's flag.
        for line in ["cargo test --features=--no-run", "cargo test --no-running"] {
            assert!(!taken(line).no_run, "{line}");
        }
    }

    #[test]
    fn a_line_with_a_flag_take_back_adds_or_with_doctests_only_says_why_it_is_not_taken() {
        for (line, flag) in [
            ("cargo test --message-format=json", "--message-format"),
            (
                "cargo test --message-format json -p api",
                "--message-format",
            ),
            ("cargo test --doc", "--doc"),
        ] {
            let why = TestLine::read(line).unwrap_err();
            assert!(why.contains(flag), "{line}: {why}");
        }
    }
}
