//! The commands of one shell line, and how each of them ended as far as the
//! line's exit status says.
//!
//! A status says little by itself: `a | b` ends as `b` did, `a; b` too, and
//! when `a && b` fails nobody knows which of the two did. So the line is read
//! here, on the machine it ran on, and only what its status does say is told.
//!
//! What cannot be read for certain is not guessed. A line with an unfinished
//! quote is no line, and of a loop or a condition nothing is said to have
//! ended.

/// A longer line holds text rather than commands, and is not read.
const LONGEST: usize = 64 * 1024;
/// How deep lines inside lines are followed: `sh -c '(…)'` is two.
const DEEPEST: u8 = 4;
/// How many brackets and quotes can be open inside each other.
const MOST_OPEN: u8 = 64;
/// A line of more commands is a program, and is not read.
const MOST_COMMANDS: usize = 256;

/// One command of a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// Its words as they were typed, with one space between them. Without what
    /// only runs it (`timeout 60`) and without where its output goes.
    pub text: String,
    /// The same for a pattern to read: the program without its folder and
    /// without the settings before it, words without their quotes, and `_` for
    /// one that holds more than a plain word can.
    pub plain: String,
    /// The folder changes that came before it (`cd web && `): the same words in
    /// another folder are another command.
    pub folder: String,
    /// How it ended, where the line's exit status says so.
    pub ok: Option<bool>,
    /// It is a script of somebody's own: `./quick.sh`, `python3 tools/all.py`.
    pub script: bool,
}

/// The commands of `line`, which ended well or badly as a whole (`ok`). `None`:
/// it cannot be read.
pub fn commands(line: &str, ok: Option<bool>) -> Option<Vec<Command>> {
    let mut read = Vec::new();
    read_line(line, ok, Told::default(), "", DEEPEST, &mut read)?;
    Some(read)
}

/// What a shell was told, by its own options or by `set`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Told {
    /// To end a line at the first command that fails (`-e`).
    stops: Holds,
    /// To let a pipeline fail when any of its commands does (`pipefail`).
    pipes: Holds,
    /// It is `sh`, which on some machines knows no `pipefail` and leaves.
    plain: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Holds {
    #[default]
    No,
    /// It was said outside the brackets, or in another part of the line.
    Perhaps,
    Yes,
}

impl Told {
    /// Read the options of a shell or of `set`: whether they say that a line
    /// comes next, and the words after them.
    fn hear<'a>(&mut self, mut words: &'a [&'a str]) -> (bool, &'a [&'a str]) {
        let mut line_is_next = false;
        while let [option, rest @ ..] = words {
            let holds = match option.as_bytes() {
                [b'-', ..] => Holds::Yes,
                [b'+', ..] => Holds::No,
                _ => break,
            };
            words = rest;
            if option.starts_with("--") {
                continue;
            }
            if option.contains('e') {
                self.stops = holds;
            }
            line_is_next |= option.contains('c');
            if option.ends_with('o') {
                match words {
                    ["errexit", ..] => self.stops = holds,
                    ["pipefail", ..] => self.pipes = holds,
                    _ => {}
                }
                words = words.get(1..).unwrap_or_default();
            }
        }
        (line_is_next, words)
    }

    /// What is known where either of two may hold.
    fn or(self, other: Self) -> Self {
        let either = |a, b| if a == b { a } else { Holds::Perhaps };
        Self {
            stops: either(self.stops, other.stops),
            pipes: either(self.pipes, other.pipes),
            plain: self.plain,
        }
    }
}

/// What stands before a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Join {
    /// Nothing, a `;`, an `&` or a new line.
    Next,
    And,
    Or,
    Pipe,
}

/// A command as it stands in the line.
struct Piece<'a> {
    text: &'a str,
    join: Join,
    /// An `&` comes after it: nobody waited for it.
    behind: bool,
}

struct Reader<'a> {
    line: &'a str,
    bytes: &'a [u8],
    at: usize,
    /// Here-documents whose text begins on the next line: the word that ends
    /// each, and whether the tabs before a line of it do not count.
    awaited: Vec<(Vec<u8>, bool)>,
    /// How many nested parts of a word it stands in.
    open: u8,
}

impl<'a> Reader<'a> {
    fn new(line: &'a str) -> Self {
        Self {
            line,
            bytes: line.as_bytes(),
            at: 0,
            awaited: Vec::new(),
            open: 0,
        }
    }

    fn after(&self) -> Option<u8> {
        self.bytes.get(self.at + 1).copied()
    }

    fn before(&self) -> Option<u8> {
        self.at.checked_sub(1).map(|at| self.bytes[at])
    }

    /// Whether a word would begin here.
    fn at_a_word(&self) -> bool {
        self.before()
            .is_none_or(|b| b.is_ascii_whitespace() || b";&|()".contains(&b))
    }

    fn skip_comment(&mut self) {
        let rest = &self.bytes[self.at..];
        let line = rest.iter().position(|b| *b == b'\n');
        self.at += line.unwrap_or(rest.len());
    }

    /// Past one character, or one part of a word that is quoted or nested.
    fn pass(&mut self) -> Option<()> {
        if self.open == MOST_OPEN {
            return None;
        }
        self.open += 1;
        let passed = self.pass_one();
        self.open -= 1;
        passed
    }

    fn pass_one(&mut self) -> Option<()> {
        match (self.bytes[self.at], self.after()) {
            (b'\\', _) => self.at += 2,
            (b'\'', _) => {
                let rest = &self.bytes[self.at + 1..];
                self.at += rest.iter().position(|b| *b == b'\'')? + 2;
            }
            (b'"', _) => self.double_quoted()?,
            (b'`', _) => self.escaped(b'`')?,
            (b'$', Some(b'\'')) => {
                self.at += 1;
                self.escaped(b'\'')?;
            }
            (b'$', Some(b'(')) => {
                self.at += 2;
                if self.bytes.get(self.at) == Some(&b'(') {
                    self.sum()?;
                } else {
                    self.nested(b')')?;
                }
            }
            (b'$', Some(b'{')) => {
                self.at += 2;
                self.nested(b'}')?;
            }
            (b'(', _) => {
                self.at += 1;
                self.nested(b')')?;
            }
            (b'<', Some(b'<')) => self.announced()?,
            _ => self.at += 1,
        }
        (self.at <= self.bytes.len()).then_some(())
    }

    /// Past a quote in which a backslash takes the next character.
    fn escaped(&mut self, close: u8) -> Option<()> {
        self.at += 1;
        loop {
            match *self.bytes.get(self.at)? {
                b'\\' => self.at += 2,
                byte => {
                    self.at += 1;
                    if byte == close {
                        return Some(());
                    }
                }
            }
        }
    }

    fn double_quoted(&mut self) -> Option<()> {
        self.at += 1;
        loop {
            match (*self.bytes.get(self.at)?, self.after()) {
                (b'"', _) => {
                    self.at += 1;
                    return Some(());
                }
                (b'\\' | b'`', _) | (b'$', Some(b'(' | b'{')) => self.pass()?,
                _ => self.at += 1,
            }
        }
    }

    /// Past what `close` ends. What joins commands in there joins them there.
    fn nested(&mut self, close: u8) -> Option<()> {
        loop {
            match *self.bytes.get(self.at)? {
                b'\n' => {
                    self.at += 1;
                    self.documents()?;
                }
                b'#' if self.at_a_word() => self.skip_comment(),
                byte if byte == close => {
                    self.at += 1;
                    return Some(());
                }
                _ => self.pass()?,
            }
        }
    }

    /// Past the rest of `$((…))`, in which nothing is a command.
    fn sum(&mut self) -> Option<()> {
        let mut open = 1;
        while open > 0 {
            match *self.bytes.get(self.at)? {
                b'(' => open += 1,
                b')' => open -= 1,
                _ => {}
            }
            self.at += 1;
        }
        Some(())
    }

    /// Past `<<` and the word that will end the here-document, or past `<<<`.
    fn announced(&mut self) -> Option<()> {
        if self.bytes[self.at..].starts_with(b"<<<") {
            self.at += 3;
            return Some(());
        }
        self.at += 2;
        let tabs = self.bytes.get(self.at) == Some(&b'-');
        self.at += usize::from(tabs);
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t')) {
            self.at += 1;
        }
        let mut word = Vec::new();
        while let Some(&byte) = self.bytes.get(self.at) {
            match byte {
                b'\'' | b'"' => {
                    let rest = &self.bytes[self.at + 1..];
                    let len = rest.iter().position(|b| *b == byte)?;
                    word.extend(&rest[..len]);
                    self.at += len + 2;
                }
                b'\\' => {
                    word.push(self.after()?);
                    self.at += 2;
                }
                b if b.is_ascii_whitespace() || b";&|<>()".contains(&b) => break,
                _ => {
                    word.push(byte);
                    self.at += 1;
                }
            }
        }
        if word.is_empty() {
            return None;
        }
        self.awaited.push((word, tabs));
        Some(())
    }

    /// Past the here-documents that the line before announced.
    fn documents(&mut self) -> Option<()> {
        for (word, tabs) in std::mem::take(&mut self.awaited) {
            loop {
                let rest = self.bytes.get(self.at..).filter(|r| !r.is_empty())?;
                let len = rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
                let mut text = &rest[..len];
                text = text.strip_suffix(b"\r").unwrap_or(text);
                while let (true, Some(more)) = (tabs, text.strip_prefix(b"\t")) {
                    text = more;
                }
                self.at = (self.at + len + 1).min(self.bytes.len());
                if text == word {
                    break;
                }
            }
        }
        Some(())
    }

    /// The commands as they stand, each with what joins it to the one before.
    fn pieces(mut self) -> Option<Vec<Piece<'a>>> {
        let mut pieces = Vec::new();
        let (mut from, mut to, mut join) = (0, None, Join::Next);
        while let Some(&byte) = self.bytes.get(self.at) {
            let here = self.at;
            let (next, width, behind) = match (byte, self.after(), self.before()) {
                (b'&', Some(b'&'), _) => (Join::And, 2, false),
                // Where a stream goes: `&> file`, `2>&1`, `<&3`, `>| file`.
                (b'&', Some(b'>'), _) => {
                    self.at += 2;
                    continue;
                }
                (b'&' | b'|', _, Some(b'>')) | (b'&', _, Some(b'<')) => {
                    self.at += 1;
                    continue;
                }
                (b'&', _, _) => (Join::Next, 1, true),
                (b'|', Some(b'|'), _) => (Join::Or, 2, false),
                (b'|', Some(b'&'), _) => (Join::Pipe, 2, false),
                (b'|', _, _) => (Join::Pipe, 1, false),
                (b';' | b'\n', _, _) => (Join::Next, 1, false),
                (b')', _, _) => return None,
                (b'#', _, _) if self.at_a_word() => {
                    to = to.or(Some(here));
                    self.skip_comment();
                    continue;
                }
                _ => {
                    self.pass()?;
                    continue;
                }
            };
            let text = self.line[from..to.unwrap_or(here)].trim();
            self.at += width;
            if byte == b'\n' {
                self.documents()?;
            }
            if !text.is_empty() {
                pieces.push(Piece { text, join, behind });
                join = next;
            } else if byte != b'\n' {
                return None;
            }
            // An empty line changes nothing: after `&&` the command may come
            // on a later one.
            (from, to) = (self.at, None);
        }
        let text = self.line[from..to.unwrap_or(self.line.len())].trim();
        if !text.is_empty() {
            pieces.push(Piece {
                text,
                join,
                behind: false,
            });
        } else if join != Join::Next {
            return None;
        }
        self.awaited.is_empty().then_some(pieces)
    }
}

/// The words of a command as they were typed, without where its output goes.
fn words(text: &str) -> Option<Vec<&str>> {
    let (mut words, mut rest, mut file_is_next) = (Vec::new(), text, false);
    loop {
        // A command that was broken into lines is one line.
        while let Some(line) = rest.trim_start().strip_prefix("\\\n") {
            rest = line;
        }
        rest = rest.trim_start();
        if rest.is_empty() {
            return Some(words);
        }
        let mut reader = Reader::new(rest);
        // `test>out.txt` is two words, and `2>&1` one.
        let mut begun = false;
        while let Some(byte) = reader.bytes.get(reader.at) {
            if byte.is_ascii_whitespace() || (matches!(byte, b'<' | b'>') && begun) {
                break;
            }
            let from = reader.at;
            reader.pass()?;
            begun |= !reader.bytes[from..reader.at]
                .iter()
                .all(|b| b"0123456789<>&|".contains(b));
        }
        let (word, after) = rest.split_at(reader.at);
        rest = after;
        let stream = word.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        let file = stream.trim_start_matches(['<', '>', '&', '|', '-']);
        if stream.starts_with(['<', '>']) && !file.starts_with('(') {
            file_is_next = file.is_empty() && !stream.ends_with('-');
        } else if !std::mem::take(&mut file_is_next) {
            words.push(word);
        }
    }
}

/// A word without its quotes.
fn value(word: &str) -> String {
    let (mut value, mut quote) = (String::with_capacity(word.len()), None);
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\'' | '"', None) => quote = Some(c),
            (_, Some(open)) if c == open => quote = None,
            ('\\', None) => value.extend(chars.next().filter(|c| *c != '\n')),
            ('\\', Some('"')) => match chars.next() {
                Some('\n') | None => {}
                Some(taken @ ('"' | '\\' | '$' | '`')) => value.push(taken),
                Some(other) => value.extend(['\\', other]),
            },
            _ => value.push(c),
        }
    }
    value
}

fn assigns(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.starts_with(|c: char| c.is_ascii_digit())
            && !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// What a command runs.
struct Program<'a> {
    name: String,
    /// The words from the program on, and the settings before it.
    words: Vec<&'a str>,
    settings: Vec<&'a str>,
    /// It belongs to a loop or a condition, or its status is turned round.
    in_a_flow: bool,
}

impl Program<'_> {
    fn text(&self) -> String {
        [&self.settings[..], &self.words[..]].concat().join(" ")
    }

    fn plain(&self) -> String {
        let simple = |c: char| !c.is_whitespace() && !"'\"\\;&|<>()`$".contains(c);
        let arguments = self.words.iter().skip(1).map(|word| value(word));
        let words = std::iter::once(self.name.clone()).chain(arguments);
        words
            .map(|word| match word.chars().all(simple) && !word.is_empty() {
                true => word,
                false => "_".to_owned(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The program of a command, past what only runs it.
fn program(text: &str) -> Option<Program<'_>> {
    let all = words(text)?;
    let mut words = &all[..];
    let (mut settings, mut in_a_flow) = (Vec::new(), false);
    loop {
        let name = value(words.first()?);
        if assigns(words[0]) && words.len() > 1 {
            settings.push(words[0]);
            words = &words[1..];
            continue;
        }
        let name = name.rsplit('/').next().unwrap_or_default().to_owned();
        // Which of its own options take a value, and how many words stand
        // before the command.
        let runs: Option<(&[&str], usize)> = match name.as_str() {
            "if" | "while" | "until" | "elif" | "then" | "else" | "do" | "{" | "!" => {
                in_a_flow = true;
                Some((&[], 0))
            }
            "for" | "case" | "select" | "function" | "fi" | "done" | "esac" | "}" | "coproc" => {
                in_a_flow = true;
                None
            }
            // `command -v npm` only says where it is.
            "command" if words.get(1).is_some_and(|word| word.starts_with('-')) => None,
            "time" | "command" | "nohup" => Some((&[], 0)),
            "sudo" => Some((&["-u", "-g"], 0)),
            "env" => Some((&["-u", "-C"], 0)),
            "nice" => Some((&["-n"], 0)),
            "stdbuf" => Some((&["-i", "-o", "-e"], 0)),
            "timeout" | "gtimeout" => Some((&["-k", "-s"], 1)),
            _ => None,
        };
        let Some((with_a_value, before)) = runs.filter(|_| words.len() > 1) else {
            return Some(Program {
                name,
                words: words.to_vec(),
                settings,
                in_a_flow,
            });
        };
        let mut skipped = 1;
        while let Some(option) = words.get(skipped).filter(|word| word.starts_with('-')) {
            skipped += 1 + usize::from(with_a_value.contains(option));
        }
        words = &words[(skipped + before).min(words.len())..];
    }
}

/// The line that a command runs as its own: in `( … )`, after `sh -c`, or
/// handed over to this program's own runner. `outside`: where it stands.
fn line_inside(program: &Program, outside: Told) -> Option<(String, Told)> {
    let words = &program.words;
    if words[0].starts_with('(') {
        let mut reader = Reader::new(words[0]);
        reader.pass()?;
        let whole = words.len() == 1 && reader.at == words[0].len();
        let line = whole.then(|| words[0][1..reader.at - 1].to_owned())?;
        // `&&` around the brackets takes `-e` away inside them.
        let stops = match outside.stops {
            Holds::No => Holds::No,
            _ => Holds::Perhaps,
        };
        return Some((line, Told { stops, ..outside }));
    }
    match program.name.as_str() {
        "sh" | "bash" | "zsh" | "dash" | "ksh" => {
            let mut told = Told {
                plain: matches!(program.name.as_str(), "sh" | "dash"),
                ..Told::default()
            };
            let (line_is_next, rest) = told.hear(&words[1..]);
            let line = rest.first().filter(|_| line_is_next)?;
            Some((value(line), told))
        }
        "contextstream-mcp" | "contextstream-mcp.exe" if words.get(1) == Some(&"run") => {
            let at = words.iter().position(|word| *word == "--")?;
            let line = match &words[at + 1..] {
                [script] => value(script),
                more => more.join(" "),
            };
            Some((line, Told::default()))
        }
        _ => None,
    }
}

/// The line that a script or another machine was given to run, in quotes:
/// `scripts/retry.sh unit "npm test"`, `ssh box 'npm test'`. Whether it ran, and
/// whether the script ended as it did, only the script knows.
fn line_handed_over(program: &Program) -> Option<String> {
    let takes_lines = program.name == "ssh" || is_a_script(program);
    let last = program.words.last().filter(|_| takes_lines)?;
    let line = value(last);
    (program.words.len() > 1 && line.trim().contains(char::is_whitespace)).then_some(line)
}

fn is_a_script(program: &Program) -> bool {
    let named_so = |word: &str| {
        let word = value(word);
        [".sh", ".bash", ".py"]
            .iter()
            .any(|end| word.ends_with(end))
    };
    match program.name.as_str() {
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "python" | "python3" => {
            let mut words = program.words.iter().skip(1);
            words
                .find(|word| !word.starts_with('-'))
                .is_some_and(|word| named_so(word))
        }
        name => named_so(name),
    }
}

/// These do not fail, or fail so seldom that the other command of the line did.
fn never_fails(name: &str) -> bool {
    matches!(
        name,
        "cd" | "echo" | "printf" | "true" | ":" | "export" | "set" | "pwd" | "date" | "sleep"
    )
}

/// Whether what stands after it in a line that ended so may not have run.
fn leaves(program: &Program, ok: Option<bool>, told: Told) -> bool {
    let status = || program.words.get(1)?.parse::<u8>().ok();
    let went_well = ok == Some(true);
    match program.name.as_str() {
        // `cd web || exit 1; npm test` ended well: it was not reached.
        "exit" | "return" => !went_well || status().is_none_or(|status| status == 0),
        "exec" => program.words.len() > 1,
        "set" => !went_well && told.plain && program.words.contains(&"pipefail"),
        _ => false,
    }
}

/// Commands that pipes join. It ends as the last of them did.
struct Pipeline {
    first: usize,
    last: usize,
    after: Join,
    /// What held when it ran.
    told: Told,
}

impl Pipeline {
    /// The commands that ended well when it did.
    fn passed(&self) -> std::ops::RangeInclusive<usize> {
        match self.told.pipes {
            Holds::Yes => self.first..=self.last,
            _ => self.last..=self.last,
        }
    }

    /// The commands one of which failed when it did.
    fn failed(&self) -> std::ops::RangeInclusive<usize> {
        match self.told.pipes {
            Holds::No => self.last..=self.last,
            _ => self.first..=self.last,
        }
    }
}

/// What stands between two of `;`, `&` and a new line: pipelines that `&&` and
/// `||` join.
#[derive(Default)]
struct List {
    pipelines: Vec<Pipeline>,
    /// Nobody waited for it, and what it sets holds in no other command.
    behind: bool,
}

fn lists(pieces: &[Piece]) -> Vec<List> {
    let mut lists: Vec<List> = Vec::new();
    for (at, piece) in pieces.iter().enumerate() {
        if piece.join == Join::Next {
            lists.push(List::default());
        }
        let Some(list) = lists.last_mut() else {
            continue;
        };
        list.behind |= piece.behind;
        match list.pipelines.last_mut() {
            Some(pipeline) if piece.join == Join::Pipe => pipeline.last = at,
            _ => list.pipelines.push(Pipeline {
                first: at,
                last: at,
                after: piece.join,
                told: Told::default(),
            }),
        }
    }
    lists
}

/// How each command ended, by its place in the line, and what the shell may
/// have been told where one of them runs.
fn endings(
    pieces: &[Piece],
    programs: &[Program],
    ok: Option<bool>,
    told: Told,
) -> (Vec<Option<bool>>, Told) {
    let mut ended = vec![None; pieces.len()];
    let before_the_last = programs.split_last().map_or(programs, |(_, before)| before);
    let known = ok.filter(|_| {
        !programs.iter().any(|program| program.in_a_flow)
            && !before_the_last
                .iter()
                .any(|program| leaves(program, ok, told))
    });
    let mut lists = lists(pieces);
    // The commands one of which failed when the line did.
    let mut may_have_failed: Vec<usize> = Vec::new();
    let (mut now, mut ever) = (told, told);
    for list in lists.iter_mut().filter(|list| !list.behind) {
        let stops = now.stops;
        // What holds whichever of the list's pipelines ran.
        let mut sure = now;
        for pipeline in &mut list.pipelines {
            let program = &programs[pipeline.first];
            if pipeline.first == pipeline.last && program.name == "set" {
                now.hear(&program.words[1..]);
                ever = ever.or(now);
            }
            match pipeline.after {
                Join::Or => now = now.or(sure),
                Join::Next => sure = now,
                Join::And | Join::Pipe => {}
            }
            pipeline.told = now;
            if now.stops != Holds::No {
                may_have_failed.extend(pipeline.failed());
            }
        }
        // Under `set -e` a pipeline that fails by itself ends the line. One of
        // several that `&&` joins does not.
        if let ([only], Some(true), Holds::Yes) = (&list.pipelines[..], known, stops) {
            ended[only.passed()].fill(Some(true));
        }
        now = now.or(sure);
    }
    let (Some(ok), Some(last)) = (known, lists.last().filter(|last| !last.behind)) else {
        return (ended, ever);
    };
    // At its end stand pipelines each of which ran because the one before it
    // had gone well. What comes right after `||` need not have run.
    let or = last.pipelines.iter().rposition(|p| p.after == Join::Or);
    let chain = &last.pipelines[or.map_or(0, |at| at + usize::from(ok))..];
    if ok {
        for pipeline in chain {
            ended[pipeline.passed()].fill(Some(true));
        }
    } else if or.is_none() {
        may_have_failed.extend(chain.iter().flat_map(Pipeline::failed));
        may_have_failed.dedup();
        if may_have_failed.len() > 1 {
            may_have_failed.retain(|at| !never_fails(&programs[*at].name));
        }
        if let [only] = may_have_failed[..] {
            ended[only] = Some(false);
        }
    }
    (ended, ever)
}

fn read_line(
    line: &str,
    ok: Option<bool>,
    told: Told,
    folder: &str,
    deeper: u8,
    read: &mut Vec<Command>,
) -> Option<()> {
    if line.len() > LONGEST {
        return None;
    }
    let pieces = Reader::new(line).pieces()?;
    // Each keeps the folder changes before it, so many of them grow fast.
    if read.len() + pieces.len() > MOST_COMMANDS {
        return None;
    }
    let programs: Vec<Program> = pieces
        .iter()
        .map(|piece| program(piece.text))
        .collect::<Option<_>>()?;
    let (endings, told) = endings(&pieces, &programs, ok, told);
    let mut folder = folder.to_owned();
    for (program, ok) in programs.iter().zip(endings) {
        if let Some((inside, told)) = line_inside(program, told).filter(|_| deeper > 0) {
            let known = read.len();
            if read_line(&inside, ok, told, &folder, deeper - 1, read).is_some() {
                continue;
            }
            read.truncate(known);
        }
        if let Some(inside) = line_handed_over(program).filter(|_| deeper > 0) {
            let known = read.len();
            let nothing = Told::default();
            if read_line(&inside, None, nothing, &folder, deeper - 1, read).is_none() {
                read.truncate(known);
            }
        }
        if program.name == "cd" {
            folder = format!("{folder}{} && ", program.text());
        } else {
            read.push(Command {
                text: program.text(),
                plain: program.plain(),
                folder: folder.clone(),
                ok,
                script: is_a_script(program),
            });
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSED: Option<bool> = Some(true);
    const FAILED: Option<bool> = Some(false);

    /// Each command of a line that ended well, and of the same line when it
    /// ended badly.
    fn read(line: &str) -> Vec<(String, Option<bool>, Option<bool>)> {
        let well = commands(line, PASSED).unwrap_or_else(|| panic!("not read: {line}"));
        let badly = commands(line, FAILED).unwrap();
        assert!(commands(line, None).unwrap().iter().all(|c| c.ok.is_none()));
        well.into_iter()
            .zip(badly)
            .map(|(well, badly)| {
                assert_eq!((&well.text, &well.folder), (&badly.text, &badly.folder));
                (format!("{}{}", well.folder, well.text), well.ok, badly.ok)
            })
            .collect()
    }

    fn is(line: &str, expected: &[(&str, Option<bool>, Option<bool>)]) {
        let expected: Vec<_> = expected
            .iter()
            .map(|(text, well, badly)| ((*text).to_owned(), *well, *badly))
            .collect();
        assert_eq!(read(line), expected, "{line}");
    }

    #[test]
    fn one_command_ends_as_its_line_does() {
        for line in [
            "npm test",
            "npm test -- --grep 'a | b; c && d' \"e & f\"",
            r"npm test -- a\;b \| c \& d",
            "npm test -- $(echo one; echo two | tail)",
            "npm test -- `echo one; echo two`",
            "npm test -- ${X:-a;b} $((1 | 2)) $'it\\'s; fine'",
            "npm run a#b",
        ] {
            is(line, &[(line, PASSED, FAILED)]);
        }
        for line in [
            "npm test;",
            "  npm   test  ",
            "npm test # first; then | more",
            "# the tests\nnpm test\n",
            "npm \\\n  test",
            // Where its output goes is no part of it.
            "npm test 2>&1",
            "npm test > out.txt 2>&1",
            "npm test>out.txt 2>> err.txt",
            "npm test &> out.txt",
            "npm test <&3 >| out.txt 2>&-",
            "npm test <<< 'a; b'",
            "2>&1 npm test",
        ] {
            is(line, &[("npm test", PASSED, FAILED)]);
        }
        is("diff <(ls a) b2>c", &[("diff <(ls a) b2", PASSED, FAILED)]);
    }

    #[test]
    fn a_pattern_reads_plain_words() {
        for (line, plain) in [
            ("npm test", "npm test"),
            (
                "CI=1 './node_modules/.bin/jest' \"--ci\" a\\ b",
                "jest --ci _",
            ),
            (
                "/usr/bin/git commit -m \"Add --dry-run\" -m fix",
                "git commit -m _ -m fix",
            ),
            (
                "npm test -- -t '' $X \"$(a; b)\" 'x|y' *.ts é",
                "npm test -- -t _ _ _ _ *.ts é",
            ),
        ] {
            let read = commands(line, PASSED).unwrap();
            assert_eq!((read.len(), read[0].plain.as_str()), (1, plain), "{line}");
        }
    }

    #[test]
    fn what_stands_after_and_ran_because_the_rest_went_well() {
        is(
            "npm run lint && npm test",
            &[("npm run lint", PASSED, None), ("npm test", PASSED, None)],
        );
        is(
            "npm run lint &&\n\n  npm test",
            &[("npm run lint", PASSED, None), ("npm test", PASSED, None)],
        );
        // Only one of these can have failed.
        is(
            "npm test && echo passed",
            &[("npm test", PASSED, FAILED), ("echo passed", PASSED, None)],
        );
        is(
            "cd web && npm test",
            &[("cd web && npm test", PASSED, FAILED)],
        );
        is(
            "cd web && npm ci && cd ui && npm test",
            &[
                ("cd web && npm ci", PASSED, None),
                ("cd web && cd ui && npm test", PASSED, None),
            ],
        );
    }

    #[test]
    fn a_status_says_nothing_of_what_came_before_the_last_part() {
        is(
            "npm test; date",
            &[("npm test", None, None), ("date", PASSED, FAILED)],
        );
        is(
            "npm test\nnpm run build",
            &[("npm test", None, None), ("npm run build", PASSED, FAILED)],
        );
        is(
            "npm test 2>&1 | tail -5",
            &[("npm test", None, None), ("tail -5", PASSED, FAILED)],
        );
        is(
            "yes | npm run migrate && npm test",
            &[
                ("yes", None, None),
                ("npm run migrate", PASSED, None),
                ("npm test", PASSED, None),
            ],
        );
        is(
            "npm test |& tail",
            &[("npm test", None, None), ("tail", PASSED, FAILED)],
        );
        is(
            "npm test || true",
            &[("npm test", None, None), ("true", None, None)],
        );
        is(
            "npm test || npm run fix && npm run build",
            &[
                ("npm test", None, None),
                ("npm run fix", None, None),
                ("npm run build", PASSED, None),
            ],
        );
        is("npm test &", &[("npm test", None, None)]);
        is(
            "npm test && npm start &",
            &[("npm test", None, None), ("npm start", None, None)],
        );
        is(
            "npm test & wait",
            &[("npm test", None, None), ("wait", PASSED, FAILED)],
        );
    }

    #[test]
    fn a_line_that_a_script_was_given_is_told_of_without_an_end() {
        for script in [
            "scripts/retry.sh unit",
            "bash scripts/retry.sh unit",
            "bash -x \"$TOOLS/retry.sh\" . unit",
            "python3 -B tools/remote.py --cpus 8",
            "ssh box",
        ] {
            let line = format!("{script} 'npm test'");
            is(&line, &[("npm test", None, None), (&line, PASSED, FAILED)]);
        }
        // Each command of it, and never one that was not asked for.
        is(
            "./retry.sh 'cd web && npm test | tail' > out.txt",
            &[
                ("cd web && npm test", None, None),
                ("cd web && tail", None, None),
                ("./retry.sh 'cd web && npm test | tail'", PASSED, FAILED),
            ],
        );
        for line in [
            "echo 'npm test'",
            "git commit -m 'npm test'",
            "./retry.sh npm",
            "./retry.sh 'npm'",
            "npm run retry.sh 'npm test'",
        ] {
            is(line, &[(line, PASSED, FAILED)]);
        }
    }

    #[test]
    fn set_e_stops_a_line_at_what_fails() {
        is(
            "set -euo pipefail\nnpm run lint\nnpm test",
            &[
                ("set -euo pipefail", None, None),
                ("npm run lint", PASSED, None),
                ("npm test", PASSED, None),
            ],
        );
        is(
            "set -e; npm test",
            &[("set -e", None, None), ("npm test", PASSED, FAILED)],
        );
        for line in [
            "sh -ec 'npm run lint; npm test'",
            "bash -o errexit -c 'npm run lint; npm test'",
        ] {
            is(
                line,
                &[("npm run lint", PASSED, None), ("npm test", PASSED, None)],
            );
        }
        // What it does inside brackets depends on what stands around them.
        is(
            "set -e; (npm run lint; npm test)",
            &[
                ("set -e", None, None),
                ("npm run lint", None, None),
                ("npm test", PASSED, None),
            ],
        );
        // It goes on after the first of two that `&&` joins.
        is(
            "set -e; npm run lint && npm test; npm run build",
            &[
                ("set -e", None, None),
                ("npm run lint", None, None),
                ("npm test", None, None),
                ("npm run build", PASSED, None),
            ],
        );
        is(
            "set -e; set +e; npm test; date",
            &[
                ("set -e", None, None),
                ("set +e", PASSED, None),
                ("npm test", None, None),
                ("date", PASSED, None),
            ],
        );
        // In the background, or in a pipe, it holds for nothing else.
        for line in ["set -e & npm test; date", "set -e | cat; npm test; date"] {
            let read = read(line);
            let test = read.iter().find(|(text, ..)| text == "npm test").unwrap();
            assert_eq!((test.1, test.2), (None, None), "{line}");
        }
        // Whatever failed first ended the line.
        is(
            "set -e && npm run lint; npm test",
            &[
                ("set -e", None, None),
                ("npm run lint", None, None),
                ("npm test", PASSED, None),
            ],
        );
    }

    #[test]
    fn pipefail_lets_a_pipeline_say_more_when_it_passes_and_less_when_it_fails() {
        for line in [
            "set -o pipefail; npm test 2>&1 | tail -5",
            "set -euo pipefail\nnpm test | tail -5",
            "set -o pipefail && npm test | tail -5",
            "bash -o pipefail -c 'npm test | tail -5'",
        ] {
            let read = read(line);
            let told: Vec<_> = read
                .iter()
                .filter(|(text, ..)| !text.contains("set"))
                .collect();
            for (text, well, badly) in &told {
                assert_eq!((well, badly), (&PASSED, &None), "{line}: {text}");
            }
            assert_eq!(told.len(), 2, "{line}");
        }
        // It holds from there on, where it was said for certain.
        for line in [
            "npm test | tail && set -o pipefail",
            "set -o pipefail; set +o pipefail; npm test | tail",
            "npm ci || set -o pipefail; npm test | tail",
            "npm ci && set -o pipefail; npm test | tail",
            "sh -c 'set -o pipefail; npm test'",
        ] {
            let read = read(line);
            let test = read.iter().find(|(text, ..)| text == "npm test").unwrap();
            assert_eq!(test.2, None, "{line}");
            assert_eq!(test.1.is_some(), line.starts_with("sh "), "{line}");
        }
    }

    #[test]
    fn what_stands_after_exit_may_not_have_run() {
        let ends = |line: &str| {
            let read = read(line);
            let test = read
                .into_iter()
                .find(|(text, ..)| text.ends_with("npm test"))
                .unwrap();
            (test.1, test.2)
        };
        assert_eq!(ends("exit 0; npm test"), (None, None));
        assert_eq!(ends("npm run lint || exit; npm test"), (None, None));
        assert_eq!(ends("exec node server.js; npm test"), (None, None));
        // It ended well, so it did not leave with 1. When it failed, perhaps.
        assert_eq!(ends("cd web || exit 1; npm test"), (PASSED, None));
        assert_eq!(ends("exec 2>&1; npm test"), (PASSED, FAILED));
        assert_eq!(ends("(exit 0); npm test"), (PASSED, FAILED));
    }

    #[test]
    fn nothing_in_a_loop_or_a_condition_is_said_to_have_ended() {
        for (line, inside) in [
            ("for i in 1 2; do npm test; done", "npm test"),
            ("if npm test; then echo ok; fi", "npm test"),
            ("while ! npm test; do sleep 1; done", "npm test"),
            ("! npm test", "npm test"),
            ("{ npm test; }", "npm test"),
        ] {
            let read = read(line);
            assert!(
                read.iter().any(|(text, ..)| text == inside),
                "{line}: {read:?}"
            );
            assert!(
                read.iter()
                    .all(|(_, well, badly)| well.is_none() && badly.is_none()),
                "{line}"
            );
        }
    }

    #[test]
    fn a_line_inside_a_line_is_read_too() {
        is(
            "(cd web && npm test)",
            &[("cd web && npm test", PASSED, FAILED)],
        );
        is(
            "(cd web && npm test) && npm run build",
            &[
                ("cd web && npm test", PASSED, None),
                ("npm run build", PASSED, None),
            ],
        );
        for line in [
            "bash -lc 'npm run lint && npm test'",
            "sh -c \"npm run lint && npm test\"",
            "/bin/zsh -o errexit -c 'npm run lint && npm test'",
            "bash -l -c 'npm run lint && npm test' name",
            "contextstream-mcp run --tool echo -- 'npm run lint && npm test'",
            "'/opt/a b/contextstream-mcp' run -- 'npm run lint && npm test'",
        ] {
            is(
                line,
                &[("npm run lint", PASSED, None), ("npm test", PASSED, None)],
            );
        }
        is(
            "contextstream-mcp run -- cargo test --locked && date",
            &[
                ("cargo test --locked", PASSED, FAILED),
                ("date", PASSED, None),
            ],
        );
        is(
            "contextstream-mcp run -- 'npm test' | tail",
            &[("npm test", None, None), ("tail", PASSED, FAILED)],
        );
        is(
            "sh -c 'echo \"a; b\"'",
            &[("echo \"a; b\"", PASSED, FAILED)],
        );
        // A script in a file is one command.
        is("sh check.sh", &[("sh check.sh", PASSED, FAILED)]);
        // Too deep to follow.
        let deep = (0..6).fold("npm test".to_owned(), |line, _| format!("({line})"));
        assert_eq!(read(&deep).len(), 1);
    }

    #[test]
    fn what_only_runs_a_command_is_left_out() {
        for line in [
            "timeout 60 npm test",
            "timeout -k 5 --foreground 2m npm test",
            "time npm test",
            "time -p nice -n 10 npm test",
            "env CI=1 npm test",
            "nohup npm test",
            "sudo -u ci npm test",
        ] {
            let read = read(line);
            assert_eq!(read.len(), 1, "{line}");
            assert!(read[0].0.ends_with("npm test"), "{line}: {read:?}");
            assert_eq!((read[0].1, read[0].2), (PASSED, FAILED), "{line}");
        }
        is("CI=1 npm test", &[("CI=1 npm test", PASSED, FAILED)]);
        is("X=1", &[("X=1", PASSED, FAILED)]);
    }

    #[test]
    fn asking_where_a_program_is_does_not_run_it() {
        is(
            "command -v pytest && command pytest",
            &[
                ("command -v pytest", PASSED, None),
                ("pytest", PASSED, None),
            ],
        );
    }

    #[test]
    fn the_text_of_a_here_document_is_no_command() {
        let message = "Show $0 today\n\nIt's `one` \"or\" more; done && (yes\nEOFX";
        let commit = format!("git commit -m \"$(cat <<'EOF'\n{message}\nEOF\n)\"");
        is(
            &format!("git add -A && {commit} && git status"),
            &[
                ("git add -A", PASSED, None),
                (&commit, PASSED, None),
                ("git status", PASSED, None),
            ],
        );
        is(
            "cat > a.js <<EOF && npm test\nif (x) { y; }\nEOF",
            &[("cat", PASSED, None), ("npm test", PASSED, None)],
        );
        is(
            "cat <<-'A' <<\"B\"\n\tone; two\n\tA\nthree | four\nB\nnpm test",
            &[("cat", None, None), ("npm test", PASSED, FAILED)],
        );
        is(
            "python3 - <<'PY'\r\nprint(1); print(2)\r\nPY\r\nnpm test\r\n",
            &[("python3 -", None, None), ("npm test", PASSED, FAILED)],
        );
    }

    #[test]
    fn what_cannot_be_read_is_no_line() {
        for line in [
            "npm test 'one",
            "npm test \"one",
            "npm test `one",
            "npm test $(one",
            "npm test ) one",
            "npm test &&",
            "npm test | ",
            "&& npm test",
            "npm test ; ; npm run build",
            "npm test \\",
            "cat <<EOF\none",
            "cat <<EOF",
            "case x in a) npm test ;; esac",
            "timeout 5",
        ] {
            assert_eq!(commands(line, PASSED), None, "{line}");
        }
        assert_eq!(commands("", PASSED), Some(vec![]));
        assert_eq!(commands(" \n# nothing\n", PASSED), Some(vec![]));
        assert_eq!(commands(&"a".repeat(LONGEST + 1), PASSED), None);
    }

    /// Whatever stands in a line, reading it ends, soon, and cuts no character
    /// in two.
    #[test]
    fn any_line_is_read_or_refused() {
        let pieces = [
            "a",
            "é",
            "🍀",
            " ",
            "\n",
            "\r\n",
            "\\",
            "'",
            "\"",
            "`",
            "$",
            "(",
            ")",
            "{",
            "}",
            "#",
            "&",
            "|",
            ";",
            "<",
            ">",
            "<<",
            "EOF",
            "=",
            "-",
            "cd ",
            "sh -c ",
            "set -e",
            "if ",
            "!",
            "timeout 1 ",
        ];
        let mut state = 0x9e37_79b9_u32;
        for _ in 0..60_000 {
            let mut line = String::new();
            for _ in 0..(state % 12) {
                // xorshift: the same lines every time.
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                line.push_str(pieces[state as usize % pieces.len()]);
            }
            state = state.wrapping_mul(0x9e37_79b1).wrapping_add(1);
            if let Some(read) = commands(&line, PASSED) {
                assert!(read.iter().all(|c| !c.text.is_empty()), "{line:?}");
            }
        }
    }

    /// Somebody waits while a line is read. So one that was made to be slow is
    /// read at once, or not at all.
    #[test]
    fn a_line_made_to_be_slow_is_read_at_once_or_refused() {
        let full = |piece: &str| piece.repeat(LONGEST / piece.len());
        let mut lines = Vec::from([
            "cd a;b;",
            "cd a && ",
            "npm test -- \"a\\\"b\" && ",
            "1",
            "<",
            "2>&1",
            "2>&1 ",
            "if ",
            "! ",
            "a=1 ",
            "timeout 1 ",
            "sudo -u a ",
            "(",
            "$(",
            "`",
            "<<a ",
            "\\\n",
            "a\n",
            "# a\n",
            "'a'",
            "\"$a\" ",
            "set -e;",
        ])
        .into_iter()
        .map(full)
        .collect::<Vec<_>>();
        lines.push(format!("sh -c '{}'", &full("cd a;b;")[..LONGEST - 9]));
        lines.push(format!("a{}", &full("1")[1..]));
        let (told, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in lines {
                assert!(line.len() <= LONGEST);
                let read = commands(&line, PASSED).unwrap_or_default();
                told.send((line[..8].to_owned(), read.len())).unwrap();
            }
        });
        let wait = std::time::Duration::from_secs(10);
        let read: Vec<_> = std::iter::from_fn(|| heard.recv_timeout(wait).ok()).collect();
        assert_eq!(read.len(), 24, "{:?} was the last", read.last());
        assert!(
            read.iter().all(|(_, read)| *read <= MOST_COMMANDS),
            "{read:?}"
        );
        let as_many = |count| "date; ".repeat(count - 1) + "date";
        let read = |count| commands(&as_many(count), PASSED).map(|read| read.len());
        assert_eq!(read(MOST_COMMANDS), Some(MOST_COMMANDS));
        assert_eq!(read(MOST_COMMANDS + 1), None);
    }
}
