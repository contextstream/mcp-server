//! The programs that a command line runs, and whether each of them is installed here.
//!
//! What cannot be read with confidence is not guessed: of such a line nothing is said to be missing.

use std::path::Path;

/// The first program `command` would run that is not installed here, when
/// that can be told with confidence. `None` when every program it runs is
/// here, and when the line is beyond a simple reading of it: then it runs here
/// as it always did. Not on Windows, where it runs with cmd. A local queue
/// wrapper among `wrappers` is read past to the program it runs.
pub fn missing_program(command: &str, wrappers: &[String]) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    // bash reads functions from these before the command, and a name may be one of them.
    if std::env::var_os("BASH_ENV").is_some_and(|value| !value.is_empty())
        || std::env::vars_os().any(|(name, _)| name.to_string_lossy().starts_with("BASH_FUNC_"))
    {
        return None;
    }
    missing_program_in(command, wrappers, std::env::var_os("PATH").as_deref())
}

/// [`missing_program`], with `PATH` given: every step of the line must be
/// read, or nothing is said.
pub fn missing_program_in(
    command: &str,
    wrappers: &[String],
    path_var: Option<&std::ffi::OsStr>,
) -> Option<String> {
    let mut programs = Vec::new();
    for step in shell_steps(command)? {
        programs.extend(step_programs(&step, wrappers)?);
    }
    programs
        .into_iter()
        .find(|program| !installed_here(program, path_var))
}

/// Whether `program` can be run here: when it names a path, an absolute one
/// that exists (a relative one is taken as there); else a file in a folder of
/// `path_var`. A relative folder in `PATH`, or no `PATH`, is taken as holding it.
pub fn installed_here(program: &str, path_var: Option<&std::ffi::OsStr>) -> bool {
    if program.contains('/') {
        let path = Path::new(program);
        return !path.is_absolute() || path.exists();
    }
    let Some(path_var) = path_var else {
        return true;
    };
    std::env::split_paths(path_var)
        .any(|folder| !folder.is_absolute() || folder.join(program).is_file())
}

/// bash's builtins: a step that starts with one runs no program by its name.
const SHELL_BUILTINS: &[&str] = &[
    ":",
    ".",
    "[",
    "alias",
    "bg",
    "bind",
    "break",
    "builtin",
    "caller",
    "cd",
    "command",
    "compgen",
    "complete",
    "compopt",
    "continue",
    "declare",
    "dirs",
    "disown",
    "echo",
    "enable",
    "eval",
    "exec",
    "exit",
    "export",
    "false",
    "fc",
    "fg",
    "getopts",
    "hash",
    "help",
    "history",
    "jobs",
    "kill",
    "let",
    "local",
    "logout",
    "mapfile",
    "popd",
    "printf",
    "pushd",
    "pwd",
    "read",
    "readarray",
    "readonly",
    "return",
    "set",
    "shift",
    "shopt",
    "source",
    "suspend",
    "test",
    "times",
    "trap",
    "true",
    "type",
    "typeset",
    "ulimit",
    "umask",
    "unalias",
    "unset",
    "wait",
];

/// bash's reserved words: a step that starts with one is beyond this reading.
const SHELL_KEYWORDS: &[&str] = &[
    "!", "[[", "]]", "{", "}", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for",
    "function", "if", "in", "select", "then", "time", "until", "while",
];

/// A word of a command line, as the shell reads it.
#[derive(Debug, Default)]
struct ShellWord {
    /// Its text, its quotes taken off.
    text: String,
    /// The shell could make something else of it: a `$`, a glob, a brace, a leading `~`.
    expands: bool,
    /// A quote or an escape was met in it.
    quoted: bool,
    /// The bytes of `text` before its first quote or escape: an assignment's `=` is among them.
    bare: usize,
}

impl ShellWord {
    /// `NAME=value` (or `NAME+=value`), its name and `=` unquoted.
    fn is_assignment(&self) -> bool {
        self.text[..self.bare]
            .split_once('=')
            .is_some_and(|(name, _)| {
                let name = name.strip_suffix('+').unwrap_or(name);
                name.bytes()
                    .next()
                    .is_some_and(|first| !first.is_ascii_digit())
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
    }
}

/// The steps of a command line being read, and the word being read.
#[derive(Default)]
struct StepReader {
    steps: Vec<Vec<ShellWord>>,
    step: Vec<ShellWord>,
    word: Option<ShellWord>,
    /// A redirection was read: the next word is its target, no word of the command.
    target: bool,
}

impl StepReader {
    fn word(&mut self) -> &mut ShellWord {
        self.word.get_or_insert_with(ShellWord::default)
    }

    fn push(&mut self, ch: char) {
        let word = self.word();
        word.text.push(ch);
        if !word.quoted {
            word.bare = word.text.len();
        }
    }

    fn push_quoted(&mut self, ch: char) {
        let word = self.word();
        word.quoted = true;
        word.text.push(ch);
    }

    fn end_word(&mut self) {
        if let Some(word) = self.word.take() {
            if !std::mem::take(&mut self.target) {
                self.step.push(word);
            }
        }
    }

    fn redirect(&mut self) -> Option<()> {
        self.end_word();
        if self.target {
            return None;
        }
        self.target = true;
        Some(())
    }

    fn end_step(&mut self) -> Option<()> {
        self.end_word();
        if self.target {
            return None;
        }
        let step = std::mem::take(&mut self.step);
        if !step.is_empty() {
            self.steps.push(step);
        }
        Some(())
    }
}

/// The steps of a command line (what `&&`, `||`, `;`, `&`, `|` and a newline
/// separate), each as its words, its redirections taken out. `None` for a
/// line beyond this simple reading: a subshell, a group, a substitution, a
/// here-document, a comment, an unclosed quote.
fn shell_steps(line: &str) -> Option<Vec<Vec<ShellWord>>> {
    let mut reader = StepReader::default();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' => reader.end_word(),
            ';' if chars.peek() == Some(&';') => return None,
            '\n' | ';' => reader.end_step()?,
            '&' if chars.peek() == Some(&'>') => {
                chars.next();
                if chars.peek() == Some(&'>') {
                    chars.next();
                }
                reader.redirect()?;
            }
            '&' | '|' => {
                if matches!(
                    (ch, chars.peek()),
                    ('&', Some('&')) | ('|', Some('|' | '&'))
                ) {
                    chars.next();
                }
                reader.end_step()?;
            }
            '>' | '<' => {
                // A descriptor's number just before it is the redirection's own.
                if reader.word.as_ref().is_some_and(|word| {
                    !word.quoted
                        && !word.text.is_empty()
                        && word.text.bytes().all(|b| b.is_ascii_digit())
                }) {
                    reader.word = None;
                }
                match (ch, chars.peek()) {
                    ('<', Some('<' | '(')) | ('>', Some('(')) => return None,
                    ('>', Some('>' | '&' | '|')) | ('<', Some('&' | '>')) => {
                        chars.next();
                    }
                    _ => {}
                }
                reader.redirect()?;
            }
            '\'' => {
                reader.word().quoted = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        inner => reader.push_quoted(inner),
                    }
                }
            }
            '"' => {
                reader.word().quoted = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '`' => return None,
                        '$' if matches!(chars.peek(), Some('(')) => return None,
                        '$' => {
                            reader.word().expands = true;
                            reader.push_quoted('$');
                        }
                        '\\' => match chars.next()? {
                            '\n' => {}
                            escaped @ ('$' | '`' | '"' | '\\') => reader.push_quoted(escaped),
                            other => {
                                reader.push_quoted('\\');
                                reader.push_quoted(other);
                            }
                        },
                        inner => reader.push_quoted(inner),
                    }
                }
            }
            '\\' => match chars.next()? {
                // The line goes on.
                '\n' => {}
                escaped => reader.push_quoted(escaped),
            },
            '$' if matches!(chars.peek(), Some('(' | '{' | '\'' | '"')) => return None,
            '`' | '(' | ')' => return None,
            '#' if reader.word.is_none() => return None,
            '$' | '*' | '?' | '[' | '{' | '}' => {
                reader.word().expands = true;
                reader.push(ch);
            }
            '~' if reader.word.is_none() => {
                reader.word().expands = true;
                reader.push(ch);
            }
            other => reader.push(other),
        }
    }
    reader.end_step()?;
    Some(reader.steps)
}

/// The programs one step runs by name or by path: its first word after its
/// assignments, and the command an `env` or a `timeout` in front of it runs, or
/// the local queue wrapper among `wrappers` that is its first word, the
/// wrapper too.
/// None for a builtin (`cd`, `echo`, `export`, ...). `None` for a step beyond
/// this reading: a reserved word (`if`, `for`, `{`, ...), a program word the
/// shell would expand, a wrapper's option this does not know.
fn step_programs(words: &[ShellWord], wrappers: &[String]) -> Option<Vec<String>> {
    let mut programs = Vec::new();
    let mut rest = words;
    loop {
        let start = rest.iter().take_while(|word| word.is_assignment()).count();
        // A step that sets its own PATH finds its program where this one does not look.
        if rest[..start].iter().any(|word| {
            word.text[..word.bare].starts_with("PATH=")
                || word.text[..word.bare].starts_with("PATH+=")
        }) {
            return None;
        }
        let Some((first, after)) = rest[start..].split_first() else {
            return Some(programs);
        };
        let text = first.text.as_str();
        if SHELL_KEYWORDS.contains(&text) {
            return None;
        }
        if SHELL_BUILTINS.contains(&text) {
            return Some(programs);
        }
        if first.expands || text.is_empty() {
            return None;
        }
        programs.push(text.to_string());
        rest = match text.rsplit('/').next().unwrap_or(text) {
            "env" => after_env(after)?,
            "timeout" => after_timeout(after)?,
            // A wrapper stands in front of the step's command, as the hook and `run` read one: a
            // listed name after it (`queue-slot cargo clippy`, `cargo` listed) is that command.
            name if programs.len() == 1 && wrappers.iter().any(|wrapper| wrapper == name) => {
                after_queue_wrapper(after)?
            }
            _ => return Some(programs),
        };
    }
}

/// What a local queue wrapper runs: the words after it, which start with the
/// command (it takes no options, and runs its first word as a program).
fn after_queue_wrapper(words: &[ShellWord]) -> Option<&[ShellWord]> {
    match words.first() {
        Some(word) if word.text.starts_with('-') || word.is_assignment() => None,
        _ => Some(words),
    }
}

/// What `env` runs: the words after its options (its assignments are read as a step's).
fn after_env(words: &[ShellWord]) -> Option<&[ShellWord]> {
    let mut rest = words;
    while let Some((word, after)) = rest.split_first() {
        match word.text.as_str() {
            "-i" | "--ignore-environment" | "-" => rest = after,
            "-u" | "--unset" => rest = after.get(1..)?,
            "--" => return Some(after),
            option if option.starts_with("--unset=") || option.starts_with("-u") => rest = after,
            option if option.starts_with('-') => return None,
            _ => break,
        }
    }
    Some(rest)
}

/// What `timeout` runs: the words after its options and its duration.
fn after_timeout(words: &[ShellWord]) -> Option<&[ShellWord]> {
    let mut rest = words;
    loop {
        let (word, after) = rest.split_first()?;
        match word.text.as_str() {
            "-k" | "-s" | "--kill-after" | "--signal" => rest = after.get(1..)?,
            "-v" | "--verbose" | "--preserve-status" | "--foreground" => rest = after,
            "--" => {
                rest = after;
                break;
            }
            option
                if option.starts_with("--kill-after=")
                    || option.starts_with("--signal=")
                    || option.starts_with("-k")
                    || option.starts_with("-s") =>
            {
                rest = after
            }
            option if option.starts_with('-') => return None,
            _ => break,
        }
    }
    rest.get(1..)
}

/// Whether the first word of a line's check names a program. The shell's own words do not
/// (`export`, `set`, `.`, `if`), and one that the shell still makes something else of does not say
/// which (`$TOOL`, `'a tool'`, `(cd`).
pub(crate) fn names_a_program(word: &str) -> bool {
    let read_by_the_shell = ['\'', '"', '`', '$', '(', ')', '{', '}', '*', '?', '['];
    let shells_own = SHELL_BUILTINS.contains(&word) || SHELL_KEYWORDS.contains(&word);
    let in_someones_home = word.starts_with('~') && !word.starts_with("~/");
    let escaped = !cfg!(windows) && word.contains('\\');
    !(shells_own || in_someones_home || escaped || word.contains(read_by_the_shell))
}
