//! What a search query is, decided in one place.
//!
//! Auto routing, the rule that keeps the API's order of rows, the check of
//! linked and related rows, and the hint that a query was searched as text
//! all ask [`classify_query`]. Each used to decide for itself, and they
//! disagreed: a sentence that mentions a glob was a question to one and a
//! pattern to another.
//!
//! Precedence, in the order of the code:
//!
//! 1. One pair of quotes around the whole query: exact text ([`QueryKind::Quoted`]).
//! 2. One pair of parentheses around a whole sentence is taken off.
//! 3. Text written without spaces in Chinese, Japanese or Korean: a sentence.
//! 4. One word: a URL or a path on either platform is a symbol; a word with
//!    glob marks is a glob; a word with marks of a regex is a regex; a plain
//!    word, a hyphenated word of prose, an abbreviation or a version is a
//!    word; anything else (an identifier, a dotted key, a code expression)
//!    is a symbol.
//! 5. Several words: a pattern when every word is a glob, or when the query
//!    carries marks only a regex has and reads as code rather than prose.
//! 6. A question or a request in words: a sentence, unless it is a few
//!    words around a symbol ("who calls handle_upload"), which is a phrase
//!    of code.
//! 7. Any other words: a phrase of code when one of them is written like
//!    code (an error message with a constant in it, a signature, a command),
//!    otherwise a phrase of prose. A phrase of prose can be a question asked
//!    without a question word or text copied from a screen; nothing in its
//!    form says which.
//!
//! When a pattern cannot be told from text, the query is text: a wrong
//! "pattern" costs the caller an empty or unverified page, a wrong "text"
//! costs one line that says how to ask for a pattern
//! ([`searched_as_text_hint`]).

/// What a query is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryKind {
    Empty,
    /// The whole query in one pair of quotes: exact text.
    Quoted,
    /// A glob as a whole: `**/merge_*.go`, `*.rs *.toml`.
    Glob,
    /// A regex as a whole: `func IsErr\w+NotExist\(`.
    Regex,
    /// One word that is a name to find as it is written: an identifier, a
    /// dotted key, a path, a URL, a code expression.
    Symbol,
    /// One word of prose: `upload`, `rate-limiting`, `e.g.`, `v1.2`.
    Word,
    /// A question or a request in words.
    Sentence,
    /// Several words with code among them: an error message with a
    /// constant, a signature, a command, a short question around a symbol.
    CodePhrase,
    /// Several plain words that are not a question by their form.
    ProsePhrase,
    /// Asks by its form who calls a named symbol: "who calls X", "callers of
    /// X", "where is X called". Only [`query_kind`] says it.
    Callers,
    /// Asks by its form what changing a named symbol breaks: "what breaks if
    /// I change X", "impact of changing X", "what depends on X". Only
    /// [`query_kind`] says it.
    Impact,
}

impl QueryKind {
    /// A glob or a regex, to be matched as one.
    pub(crate) fn is_pattern(self) -> bool {
        matches!(self, Self::Glob | Self::Regex)
    }
}

const QUESTION_WORDS: &[&str] = &[
    "how", "what", "where", "why", "when", "which", "who", "whose", "does", "do", "did", "is",
    "are", "was", "were", "can", "could", "should", "would", "will", "has", "have", "explain",
    "show", "find", "list", "tell", "describe",
];

/// Words of code and of commands that are not also words of prose.
const CODE_WORDS: &[&str] = &[
    "fn",
    "func",
    "pub",
    "async",
    "def",
    "struct",
    "impl",
    "mut",
    "const",
    "var",
    "enum",
    "trait",
    "int",
    "void",
    "namespace",
    "extern",
    "await",
    "let",
    "npm",
    "git",
    "docker",
    "cargo",
    "pip",
    "yarn",
    "sudo",
    "curl",
    "kubectl",
    "select",
];

/// Marks only a regex is written with.
const STRONG_REGEX_MARKS: &[&str] = &[
    "\\w", "\\d", "\\s", "\\b", "\\W", "\\D", "\\S", "\\B", "\\(", "\\)", "\\[", "\\]", "\\{",
    "\\}", "\\*", "\\+", "\\?", "\\|", "\\^", "\\$", "(?",
];

const CODE_MARKERS: &[&str] = &["TODO", "FIXME", "HACK", "XXX"];

/// The words of a query. A space inside braces does not end a word, so
/// `*.{ts, tsx}` is one.
fn words(query: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut depth = 0usize;
    let mut start = None;
    for (index, ch) in query.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if ch.is_whitespace() && depth == 0 {
            if let Some(begin) = start.take() {
                found.push(&query[begin..index]);
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(begin) = start {
        found.push(&query[begin..]);
    }
    found
}

fn is_url(word: &str) -> bool {
    word.contains("://") || (word.starts_with("git@") && word.contains(':'))
}

fn has_drive(word: &str) -> bool {
    let mut chars = word.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    ) && word.len() > 2
}

/// A path written with backslashes: `C:\work\data`, `src\domains\search.rs`.
/// Its backslashes are separators, not the escapes of a regex.
fn is_windows_path(word: &str) -> bool {
    if !word.contains('\\') {
        return false;
    }
    let drive = has_drive(word);
    let body = if drive { &word[2..] } else { word };
    let mut segments: Vec<&str> = body.split('\\').collect();
    if segments.first() == Some(&"") {
        segments.remove(0);
        // A UNC path starts with two: `\\server\share\src.rs`.
        if !drive && segments.first() == Some(&"") {
            segments.remove(0);
        }
    }
    if segments.is_empty() || segments.iter().any(|segment| segment.is_empty()) {
        return false;
    }
    let named = segments.iter().all(|segment| {
        segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
            && (segment
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                || matches!(*segment, "." | ".."))
    });
    if !named {
        return false;
    }
    let last = segments[segments.len() - 1];
    drive || segments.len() >= 3 || (last.trim_matches('.').contains('.') && segments.len() >= 2)
}

/// A character class with a range, a negation or a quantifier after it:
/// `[A-Z]`, `[^/]`, `[abc]+`. `array[0]` and `[id]` have none of these.
fn has_regex_class(word: &str) -> bool {
    let mut rest = word;
    while let Some(open) = rest.find('[') {
        let Some(length) = rest[open + 1..].find(']') else {
            return false;
        };
        let inner = &rest[open + 1..open + 1 + length];
        let after = rest[open + 1 + length + 1..].chars().next();
        // A range is `a-z`, `A-Z` or `0-9`: two single characters of one
        // class. `[data-testid]` and `dp[i-1]` are an attribute and an index.
        let bytes = inner.as_bytes();
        let range = (0..bytes.len().saturating_sub(2)).any(|at| {
            let (low, dash, high) = (bytes[at], bytes[at + 1], bytes[at + 2]);
            let alone_before = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
            let alone_after = at + 3 >= bytes.len() || !bytes[at + 3].is_ascii_alphanumeric();
            let one_class = (low.is_ascii_lowercase() && high.is_ascii_lowercase())
                || (low.is_ascii_uppercase() && high.is_ascii_uppercase())
                || (low.is_ascii_digit() && high.is_ascii_digit());
            dash == b'-' && one_class && low < high && alone_before && alone_after
        });
        if inner.starts_with('^')
            || range
            || (!inner.is_empty() && matches!(after, Some('+' | '*' | '{')))
        {
            return true;
        }
        rest = &rest[open + 1 + length + 1..];
    }
    false
}

fn has_strong_regex_marks(word: &str, first: bool) -> bool {
    if is_url(word) || is_windows_path(word) {
        return false;
    }
    if STRONG_REGEX_MARKS.iter().any(|mark| word.contains(mark)) || has_regex_class(word) {
        return true;
    }
    // An anchor at the start of the query: `^func`, `^#[derive`.
    first
        && word.strip_prefix('^').is_some_and(|rest| {
            rest.chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic() || matches!(ch, '#' | '[' | '(' | '\\'))
        })
}

/// A bar between alternatives with no space on either side and not doubled:
/// inside parentheses (`(Lock|TryLock)`) or, with `outside`, outside them
/// (`fn foo|fn bar`). `(a | b)` and `a || b` are code, not alternation.
fn has_alternation(word: &str, outside: bool) -> bool {
    let chars: Vec<char> = word.chars().collect();
    let mut depth = 0usize;
    for (index, ch) in chars.iter().enumerate() {
        match *ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '|' if (depth > 0) != outside => {
                let before = if index > 0 { chars[index - 1] } else { ' ' };
                let after = chars.get(index + 1).copied().unwrap_or(' ');
                // `(|x| …)`, `, |e| …`: a closure's parameters, not a choice.
                // `(,|;)` is a choice of punctuation.
                if matches!(before, '(' | ',')
                    && (after.is_alphabetic() || matches!(after, '_' | '|'))
                {
                    continue;
                }
                if !matches!(before, ' ' | '|') && !matches!(after, ' ' | '|') {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Marks a regex has and other text can have too: `\.`, `.*`, an alternation,
/// a trailing `$`, a quantifier after a group.
fn has_weak_regex_marks(word: &str, last: bool, several_words: bool) -> bool {
    if is_url(word) || is_windows_path(word) {
        return false;
    }
    if word.contains("\\.") || word.contains(".*") || word.contains(".+") {
        return true;
    }
    if has_alternation(word, false) || (several_words && has_alternation(word, true)) {
        return true;
    }
    if last && word.len() > 1 && word.ends_with('$') && !word.ends_with("\\$") {
        return true;
    }
    [")?", ")+", ")*"].iter().any(|mark| {
        word.match_indices(mark)
            .any(|(at, _)| !(*mark == ")?" && ends_a_try(word, at) && closes_a_call(word, at)))
    })
}

/// Whether the `?` after the `)` at `at` ends an expression, as Rust's `?`
/// does (`foo()?`, `foo()?;`, `foo()?.bar`), rather than making the group
/// before it optional (`err(or)?_code`).
fn ends_a_try(word: &str, at: usize) -> bool {
    matches!(
        word[at + 2..].chars().next(),
        None | Some(';' | '.' | ')' | ',')
    )
}

/// Whether the `)` at `at` closes a call (`parse_config()?`, `foo(x)?`):
/// the `(` it matches follows a name. Rust's `?` after a call is code.
fn closes_a_call(word: &str, at: usize) -> bool {
    let bytes = word.as_bytes();
    let mut depth = 0usize;
    for index in (0..=at).rev() {
        match bytes[index] {
            b')' => depth += 1,
            b'(' => {
                depth -= 1;
                if depth == 0 {
                    return index > 0
                        && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_');
                }
            }
            _ => {}
        }
    }
    // The `(` it closes is in an earlier word: `e.to_string())?`.
    depth > 0
}

/// A path with glob marks and nothing of a regex: `**/merge_*.go`.
fn is_glob(word: &str) -> bool {
    if !word.contains('*') || word.contains(".*") {
        return false;
    }
    if word.contains('\\') && !is_windows_path(word) {
        return false;
    }
    word.chars().all(|ch| {
        ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                '_' | '.'
                    | '/'
                    | '\\'
                    | '-'
                    | '*'
                    | '?'
                    | '{'
                    | '}'
                    | '['
                    | ']'
                    | ','
                    | '!'
                    | '@'
                    | '~'
                    | ' '
            )
    })
}

fn all_cased_are_upper(text: &str) -> bool {
    text.chars().any(char::is_uppercase) && !text.chars().any(char::is_lowercase)
}

/// A word of prose: letters, with an apostrophe or hyphens, not written
/// like code. A short acronym (`API`, `CI`) is prose.
fn is_prose_word(word: &str) -> bool {
    let word = word.trim_matches([',', '.', ';', ':', '!', '?', '"', '\'', '(', ')']);
    if word.is_empty() || CODE_WORDS.contains(&word.to_lowercase().as_str()) {
        return false;
    }
    if !word
        .chars()
        .all(|ch| ch.is_alphabetic() || matches!(ch, '\'' | '-'))
    {
        return false;
    }
    if word.contains('-') {
        let parts_are_words = word.split('-').filter(|part| !part.is_empty()).all(|part| {
            let mut chars = part.chars();
            let first = chars.next();
            let rest_lower = !chars.any(char::is_uppercase);
            part.chars().all(char::is_alphabetic) && first.is_some() && rest_lower
        });
        if !parts_are_words {
            return false;
        }
    }
    let core: String = word
        .chars()
        .filter(|ch| !matches!(ch, '\'' | '-'))
        .collect();
    if core.is_empty() || CODE_MARKERS.contains(&core.as_str()) {
        return false;
    }
    if all_cased_are_upper(&core) {
        return core.chars().count() <= 4;
    }
    !core.chars().skip(1).any(char::is_uppercase)
}

fn is_number_like(word: &str) -> bool {
    !word.is_empty()
        && word.starts_with(|ch: char| ch.is_ascii_digit())
        && word.ends_with(|ch: char| ch.is_ascii_digit())
        && word
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | ':'))
        && !word.contains("..")
        && !word.contains("::")
        && !word.contains(".:")
        && !word.contains(":.")
}

fn is_identifier(word: &str) -> bool {
    let mut chars = word.chars();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// A word written like code: an identifier with a capital inside it, an
/// underscore or a digit, a constant, a quoted term, a number, a path, or a
/// word with the punctuation of code. A path glob is a scope, not a symbol.
fn is_code_shaped(word: &str) -> bool {
    let word = word.trim_matches([',', ';', '!', '?']);
    if word.is_empty() {
        return false;
    }
    let mut chars = word.chars();
    if let (Some(open), Some(close)) = (chars.next(), chars.next_back()) {
        if word.chars().count() >= 3 && matches!(open, '"' | '\'' | '`') && open == close {
            return true;
        }
    }
    let word = word.trim_matches(['"', '\'']);
    if word.is_empty() {
        return false;
    }
    if is_url(word) || is_windows_path(word) {
        return true;
    }
    if is_glob(word) {
        return false;
    }
    if is_number_like(word) {
        return true;
    }
    let core = word.trim_matches(['.', ':']);
    if is_identifier(core) {
        if core.contains('_') || core.chars().any(|ch| ch.is_ascii_digit()) {
            return true;
        }
        if CODE_MARKERS.contains(&core) {
            return true;
        }
        if all_cased_are_upper(core) {
            return core.len() >= 5;
        }
        return core.chars().skip(1).any(char::is_uppercase);
    }
    let body = word.trim_end_matches(['.', ':', ',']);
    word.chars()
        .any(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        && body.chars().any(|ch| {
            matches!(
                ch,
                '(' | ')'
                    | '{'
                    | '}'
                    | '['
                    | ']'
                    | '<'
                    | '>'
                    | '='
                    | '/'
                    | '\\'
                    | ':'
                    | ';'
                    | '.'
                    | '|'
                    | '&'
                    | '$'
                    | '#'
                    | '@'
                    | '`'
                    | '*'
                    | '+'
            )
        })
}

fn cjk_chars(query: &str) -> usize {
    query
        .chars()
        .filter(|ch| {
            matches!(*ch, '\u{3040}'..='\u{30ff}' | '\u{4e00}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}')
        })
        .count()
}

/// Three ASCII letters or underscores in a row: a word of Latin script.
fn has_latin_word(query: &str) -> bool {
    let mut run = 0usize;
    for ch in query.chars() {
        if ch.is_ascii_alphabetic() || ch == '_' {
            run += 1;
            if run >= 3 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// A file name: a stem and an extension of one to five ASCII letters or
/// digits, in any script: `目录配置.rs`, `file?.rs`.
fn has_file_extension(word: &str) -> bool {
    word.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && (1..=5).contains(&extension.len())
            && extension.chars().all(|ch| ch.is_ascii_alphanumeric())
            && extension.chars().any(|ch| ch.is_ascii_alphabetic())
    })
}

/// Extensions of source and config files, by which `file?.rs` reads as a
/// file name with `?` for one character while `foo?.bar` reads as code
/// (optional chaining).
const FILE_EXTENSIONS: &[&str] = &[
    "rs", "go", "ts", "tsx", "js", "jsx", "mjs", "py", "rb", "java", "kt", "c", "h", "cc", "cpp",
    "hpp", "cs", "swift", "php", "scala", "sh", "sql", "md", "json", "yaml", "yml", "toml", "xml",
    "html", "css", "scss", "vue", "txt", "proto", "tmpl",
];

/// A file name with `?` for one character: `file?.rs`.
fn is_question_mark_glob(word: &str) -> bool {
    word.contains('?')
        && !word.ends_with('?')
        && !word.contains("?.")
        && word
            .rsplit_once('.')
            .is_some_and(|(_, extension)| FILE_EXTENSIONS.contains(&extension))
        && word
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '/' | '-' | '?'))
}

/// A counted repeat, `{2,4}` or `{2,}`, after a character: `foo{2,4}`.
fn has_counted_repeat(word: &str) -> bool {
    let mut rest = word;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        if open > 0 {
            if let Some(close) = after.find('}') {
                let inner = &after[..close];
                if let Some((low, high)) = inner.split_once(',') {
                    if !low.is_empty()
                        && low.chars().all(|ch| ch.is_ascii_digit())
                        && high.chars().all(|ch| ch.is_ascii_digit())
                    {
                        return true;
                    }
                }
            }
        }
        rest = after;
    }
    false
}

/// Letters of a script written without spaces between words (Thai, Lao,
/// Khmer, Myanmar).
fn unspaced_script_chars(word: &str) -> usize {
    word.chars()
        .filter(|ch| {
            matches!(*ch, '\u{0e00}'..='\u{0eff}' | '\u{1780}'..='\u{17ff}' | '\u{1000}'..='\u{109f}')
        })
        .count()
}

/// A name in code that carries a mark of a pattern: `destroy$` (an
/// observable), `*args`, `**kwargs` (a splat), `char*` (a pointer type),
/// `data?.json` (optional chaining), `App\Services` (a namespace),
/// `\section{x}` (a markup command).
fn is_marked_name(word: &str) -> bool {
    let identifier = |text: &str| {
        text.chars()
            .next()
            .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
            && text.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
    };
    // `destroy$`, `this.destroy$`: an observable, plain or as a field.
    if let Some(name) = word.strip_suffix('$') {
        if !name.is_empty() && name.split('.').all(identifier) {
            return true;
        }
    }
    let unstarred = word.trim_start_matches('*');
    if word.len() - unstarred.len() <= 2 && word.starts_with('*') && identifier(unstarred) {
        return true;
    }
    if let Some(name) = word.strip_suffix('*') {
        if identifier(name) && name.chars().last().is_some_and(char::is_alphabetic) {
            return true;
        }
    }
    if word.contains("?.") && !word.contains('*') && !word.contains('/') {
        let parts: Vec<&str> = word.split("?.").collect();
        if parts.len() >= 2
            && parts
                .iter()
                .all(|part| identifier(part.trim_end_matches("()")))
        {
            return true;
        }
    }
    if word.contains('\\') && !word.starts_with('\\') {
        let parts: Vec<&str> = word.split('\\').collect();
        if parts.len() >= 2
            && parts.iter().all(|part| {
                // `App\Services`, not `Error\S`: a part of one letter after a
                // backslash is a regex class.
                part.len() >= 2
                    && identifier(part)
                    && part.chars().next().is_some_and(char::is_uppercase)
            })
        {
            return true;
        }
    }
    if let Some(command) = word.strip_prefix('\\') {
        let name: String = command
            .chars()
            .take_while(char::is_ascii_alphabetic)
            .collect();
        let rest = &command[name.len()..];
        // `\section{x}`: a command with an argument. A backslash word
        // alone (`\bTODO`) or with a count (`\bfoo{2}`) is a regex.
        let argument = rest
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
            .filter(|inner| {
                !inner.is_empty() && !inner.chars().all(|ch| ch.is_ascii_digit() || ch == ',')
            });
        if name.len() >= 2 && argument.is_some() {
            return true;
        }
    }
    false
}

fn single_word_kind(word: &str) -> QueryKind {
    if is_marked_name(word) {
        return QueryKind::Symbol;
    }
    // A URL written as a regex: anchored, or with a regex escape.
    if is_url(word)
        && (word.starts_with('^') || STRONG_REGEX_MARKS.iter().any(|mark| word.contains(mark)))
    {
        return QueryKind::Regex;
    }
    if is_url(word) || is_windows_path(word) {
        return QueryKind::Symbol;
    }
    if is_glob(word) || is_question_mark_glob(word) {
        return QueryKind::Glob;
    }
    if has_strong_regex_marks(word, true)
        || has_weak_regex_marks(word, true, false)
        || has_counted_repeat(word)
    {
        return QueryKind::Regex;
    }
    // A run of a script written without spaces is a sentence of words.
    if unspaced_script_chars(word) >= 6 {
        return QueryKind::Sentence;
    }
    // A word in any alphabet: `café`, `upload`.
    let letters_only = word.chars().all(char::is_alphabetic);
    if letters_only && !is_code_shaped(word) {
        return QueryKind::Word;
    }
    // `rate-limiting`, `end-to-end`: hyphenated lowercase reads as prose.
    let hyphenated_prose = word.contains('-')
        && word
            .split('-')
            .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_lowercase()));
    // `e.g.`, `i.e.`.
    let abbreviation = word.len() >= 4
        && word.ends_with('.')
        && word
            .trim_end_matches('.')
            .split('.')
            .all(|part| part.len() == 1 && part.chars().all(|ch| ch.is_ascii_alphabetic()));
    // `v1.2`, `1.0.136`.
    let version = {
        let digits = word.strip_prefix('v').unwrap_or(word);
        digits.contains('.')
            && digits
                .split('.')
                .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
    };
    if hyphenated_prose || abbreviation || version {
        return QueryKind::Word;
    }
    QueryKind::Symbol
}

/// The text of a query that is one quoted literal: one pair of double or
/// single quotes, or backticks, around the whole query, with no quote of
/// the same kind inside except an escaped one (`\"`), which is part of the
/// text. `None` for anything else, `"foo" or "bar"` among them: that is two
/// literals, not one. Routing, the text sent to the API and the check of
/// returned rows all read the literal from here.
pub(crate) fn quoted_literal(query: &str) -> Option<String> {
    let text = query.trim();
    for quote in ['"', '\'', '`'] {
        if text.chars().count() < 2 || !text.starts_with(quote) || !text.ends_with(quote) {
            continue;
        }
        let inner = &text[quote.len_utf8()..text.len() - quote.len_utf8()];
        let mut literal = String::with_capacity(inner.len());
        let mut chars = inner.chars().peekable();
        let mut one_literal = true;
        while let Some(ch) = chars.next() {
            if ch == '\\' && chars.peek() == Some(&quote) {
                literal.push(quote);
                chars.next();
            } else if ch == quote {
                one_literal = false;
                break;
            } else {
                literal.push(ch);
            }
        }
        if !one_literal {
            return None;
        }
        let literal = literal.trim();
        return (!literal.is_empty()).then(|| literal.to_string());
    }
    None
}

/// What `query` is. The module's documentation gives the precedence.
pub(crate) fn classify_query(query: &str) -> QueryKind {
    let mut text = query.trim();
    if text.is_empty() {
        return QueryKind::Empty;
    }
    if quoted_literal(text).is_some() {
        return QueryKind::Quoted;
    }
    if text.starts_with('(') && text.ends_with(')') && text.contains(' ') {
        let inner = &text[1..text.len() - 1];
        if !inner.contains('(') && !inner.contains(')') {
            text = inner.trim();
        }
    }
    let words = words(text);
    if words.is_empty() {
        return QueryKind::Empty;
    }
    // A sentence in Han, kana or Hangul, also around an acronym (more of
    // those characters than ASCII letters); a file name in them is a name.
    let cjk = cjk_chars(text);
    let ascii_letters = text.chars().filter(char::is_ascii_alphabetic).count();
    if cjk >= 4
        && (!has_latin_word(text) || cjk > ascii_letters)
        && !(words.len() == 1 && has_file_extension(text))
    {
        return QueryKind::Sentence;
    }
    let first = words[0]
        .to_lowercase()
        .trim_matches(['¿', '¡', '"', '\'', '('])
        .to_string();
    let asks = QUESTION_WORDS.contains(&first.as_str())
        || (text.ends_with('?') && !text.ends_with("\\?") && words.len() >= 3)
        || text.starts_with('¿');
    if words.len() == 1 {
        return single_word_kind(words[0]);
    }

    let prose = words.iter().filter(|word| is_prose_word(word)).count();
    if words.iter().all(|word| is_glob(word)) {
        return QueryKind::Glob;
    }
    let strong = words
        .iter()
        .enumerate()
        .any(|(index, word)| has_strong_regex_marks(word, index == 0));
    // A union type after an annotation (`x: string|undefined`) is code.
    let is_type_union = |word: &str| {
        let parts: Vec<&str> = word
            .trim_end_matches([')', ',', ';', '>', '='])
            .split('|')
            .collect();
        parts.len() >= 2
            && parts.iter().all(|part| {
                part.chars()
                    .next()
                    .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
                    && part.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
            })
    };
    let weak = text.starts_with('^')
        || words.iter().enumerate().any(|(index, word)| {
            let annotated = index > 0 && words[index - 1].ends_with(':') && is_type_union(word);
            // `private destroy$`: the `$` of an observable is no anchor.
            !annotated
                && !is_marked_name(word)
                && has_weak_regex_marks(word, index + 1 == words.len(), true)
        });
    // Marks only a regex has, in a query that is not mostly prose.
    if strong && prose < 4 {
        return QueryKind::Regex;
    }
    // Marks other text has too: a regex only when nothing else reads as
    // words, it does not ask, and it holds no `||`.
    if weak && !strong && prose <= 1 && !asks && !text.contains("||") {
        return QueryKind::Regex;
    }

    let code = words.iter().any(|word| is_code_shaped(word))
        || CODE_WORDS.contains(&words[0].to_lowercase().as_str());
    if asks && words.len() >= 3 {
        return if prose >= 4 || !code {
            QueryKind::Sentence
        } else {
            QueryKind::CodePhrase
        };
    }
    let other = words.iter().any(|word| !is_prose_word(word));
    if code || (other && prose + 1 < words.len()) {
        QueryKind::CodePhrase
    } else {
        QueryKind::ProsePhrase
    }
}

/// What a question about a named symbol asks of the code graph, by its form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StructureAsk {
    /// Who calls it: "who calls X", "callers of X", "where is X called".
    Callers,
    /// What changing it breaks: "what breaks if I change X", "impact of
    /// changing X", "what depends on X".
    Impact,
}

impl StructureAsk {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Callers => "callers",
            Self::Impact => "impact",
        }
    }
}

/// A question about one named symbol: what it asks, the symbol as the
/// graph knows it (the last segment), and what the question wrote before
/// it (`Repo` of `Repo.Save`, `pull` of `pull::check`), if anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StructureQuestion {
    pub(crate) ask: StructureAsk,
    pub(crate) symbol: String,
    pub(crate) qualifier: Option<String>,
}

/// The phrasings of a structure question: what comes before the symbol,
/// what comes after it, what is asked, and whether the symbol must be
/// written as code. Lowercase; the symbol keeps its own case. "Calls",
/// "callers", "called" and "what breaks if I change" ask about a function;
/// "uses", "used", "usages of" and "depends on" are said of files,
/// settings and dependencies as much as of functions, so they ask the graph
/// only about a symbol written as code: a qualified id (`path::name`,
/// `a::b`), `Type.method`, or `name()`.
const STRUCTURE_PHRASINGS: &[(&str, &str, StructureAsk, bool)] = &[
    ("who calls ", "", StructureAsk::Callers, false),
    ("what calls ", "", StructureAsk::Callers, false),
    ("who uses ", "", StructureAsk::Callers, true),
    ("what uses ", "", StructureAsk::Callers, true),
    ("callers of ", "", StructureAsk::Callers, false),
    ("usages of ", "", StructureAsk::Callers, true),
    ("find callers of ", "", StructureAsk::Callers, false),
    ("where do we call ", "", StructureAsk::Callers, false),
    ("where is ", " called", StructureAsk::Callers, false),
    ("where is ", " used", StructureAsk::Callers, true),
    ("where is ", " called from", StructureAsk::Callers, false),
    ("what depends on ", "", StructureAsk::Impact, true),
    (
        "what breaks if i change the signature of ",
        "",
        StructureAsk::Impact,
        false,
    ),
    ("what breaks if i change ", "", StructureAsk::Impact, false),
    ("what breaks if we change ", "", StructureAsk::Impact, false),
    ("what breaks if ", " changes", StructureAsk::Impact, false),
    (
        "what would break if i change ",
        "",
        StructureAsk::Impact,
        false,
    ),
    (
        "what would break if i changed ",
        "",
        StructureAsk::Impact,
        false,
    ),
    (
        "what is affected by changing ",
        "",
        StructureAsk::Impact,
        false,
    ),
    ("impact of changing ", "", StructureAsk::Impact, false),
];

/// Whether a written name is a file name: its last dotted part is a file
/// extension.
fn names_a_file(written: &str) -> bool {
    written
        .rsplit_once('.')
        .is_some_and(|(stem, extension)| !stem.is_empty() && FILE_EXTENSIONS.contains(&extension))
}

/// Whether a name is written in capitals only (`API_KEY`, `README`,
/// `MAX_RETRIES`): a setting, a constant or a file, not a function.
fn written_in_capitals(name: &str) -> bool {
    let last = name.rsplit('.').next().unwrap_or(name);
    let letters: Vec<char> = last.chars().filter(|ch| ch.is_alphabetic()).collect();
    letters.len() >= 2 && letters.iter().all(|ch| ch.is_uppercase())
}

/// A name written like code: an identifier with a capital inside it, an
/// underscore or a digit (`CheckPullMergeable`, `processAvatarImage`,
/// `parse_config`). A plain word (`upload`, `Login`) is not taken for a
/// symbol: "who calls support" is a question for people.
fn identifier_written_like_code(name: &str) -> bool {
    let Some(first) = name.chars().next() else {
        return false;
    };
    name.len() >= 3
        && (first.is_alphabetic() || first == '_')
        && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
        && name
            .chars()
            .skip(1)
            .any(|ch| ch.is_uppercase() || ch == '_' || ch.is_ascii_digit())
}

/// A relative path to a file as the graph's ids begin (`store/repo.go`):
/// segments of letters, digits, `_`, `-` and `.`, the last with a lowercase
/// extension.
fn relative_file_path(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    path.split('/').all(|segment| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
    }) && file.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && (1..=5).contains(&extension.len())
            && extension.chars().all(|ch| ch.is_ascii_lowercase())
    })
}

fn is_identifier_segment(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
        && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
}

/// The symbol a structure question names, as (symbol, qualifier): an
/// identifier written like code, the graph's id of one function
/// (`path/to/file.go::Name`), `Type.method` or a path `a::b::symbol` (each
/// segment an identifier, the type or a segment written like code or
/// capitalised). `None` for anything else, a phrase of words among them.
fn structure_symbol(written: &str) -> Option<(String, Option<String>)> {
    let written = written.trim().trim_matches('`').trim_end_matches("()");
    if identifier_written_like_code(written) {
        return Some((written.to_string(), None));
    }
    // The graph's id of one function: `path/to/file.go::Name`, or of a
    // method, `path/to/file.go::Type.method` (Python, Go, Java, C#), the
    // file at the root (`main.go::Repo.Save`) or under a folder.
    if let Some((path, symbol)) = written.rsplit_once("::") {
        if relative_file_path(path)
            && symbol.split('.').count() <= 2
            && symbol.split('.').all(is_identifier_segment)
        {
            return Some((symbol.to_string(), Some(path.to_string())));
        }
    }
    let (qualifier, symbol) = written
        .rsplit_once("::")
        .or_else(|| written.rsplit_once('.'))?;
    let segments: Vec<&str> = qualifier
        .split("::")
        .flat_map(|part| part.split('.'))
        .collect();
    if !is_identifier_segment(symbol)
        || !segments
            .iter()
            .all(|segment| is_identifier_segment(segment))
    {
        return None;
    }
    let code_like = identifier_written_like_code(symbol)
        || segments.iter().any(|segment| {
            identifier_written_like_code(segment)
                || segment.chars().next().is_some_and(char::is_uppercase)
        })
        || written.contains("::");
    code_like.then(|| (symbol.to_string(), Some(qualifier.to_string())))
}

/// The structure question a query asks by its form, if it is one: one of
/// the phrasings around a single named symbol, which may be written in
/// backticks or with `()`. Prose that holds the same words around anything
/// but a symbol (`who calls the support line`) is not one.
pub(crate) fn structure_question(query: &str) -> Option<StructureQuestion> {
    let trimmed = query.trim().trim_end_matches(['?', '.']).trim();
    let lower = trimmed.to_lowercase();
    STRUCTURE_PHRASINGS
        .iter()
        .find_map(|(before, after, ask, needs_code)| {
            if !lower.starts_with(before) || !lower.ends_with(after) {
                return None;
            }
            // The phrasings are ASCII, so the same byte offsets hold in `trimmed`.
            let end = trimmed.len().checked_sub(after.len())?;
            let written = trimmed.get(before.len()..end)?;
            if written.trim().contains(char::is_whitespace) {
                return None;
            }
            let bare = written.trim().trim_matches('`');
            let called_as_code = bare.ends_with("()");
            if names_a_file(bare.trim_end_matches("()")) {
                return None;
            }
            let (symbol, qualifier) = structure_symbol(written)?;
            if written_in_capitals(&symbol)
                || (*needs_code && !called_as_code && qualifier.is_none())
            {
                return None;
            }
            Some(StructureQuestion {
                ask: *ask,
                symbol,
                qualifier,
            })
        })
}

/// What `query` is, a question about a named symbol included: `Callers` or
/// `Impact` when it asks by its form who calls a symbol or what changing it
/// breaks, else [`classify_query`]. Routing, ordering and the row check read
/// [`classify_query`], so a structure question that falls back to the
/// ordinary search is searched as it always was.
pub(crate) fn query_kind(query: &str) -> QueryKind {
    match structure_question(query).map(|question| question.ask) {
        Some(StructureAsk::Callers) => QueryKind::Callers,
        Some(StructureAsk::Impact) => QueryKind::Impact,
        None => classify_query(query),
    }
}

/// How many words a query has, as the classifier counts them.
pub(crate) fn word_count(query: &str) -> usize {
    words(query.trim()).len()
}

/// For a query that was searched as text and holds marks a pattern is
/// written with: the one line that says so and how to ask for a pattern.
/// `None` for a pattern, and for text with no such mark.
pub(crate) fn searched_as_text_hint(query: &str) -> Option<&'static str> {
    let kind = classify_query(query);
    if kind.is_pattern() || matches!(kind, QueryKind::Empty | QueryKind::Quoted) {
        return None;
    }
    let text = query.trim();
    let words = words(text);
    let marked = words.iter().enumerate().any(|(index, word)| {
        if is_url(word) || is_windows_path(word) {
            return false;
        }
        word.contains('*')
            // Searched as names, readable as patterns: `get(_mut)?`,
            // `[a-zA-Z]`, `file?.rs`.
            || word.contains(")?")
            || (word.contains('?') && word.contains('.'))
            || (word.contains('[') && word.contains('-') && word.contains(']'))
            || has_strong_regex_marks(word, index == 0)
            || has_weak_regex_marks(word, index + 1 == words.len(), words.len() > 1)
    });
    marked.then_some("Searched as text. To match it as a glob or a regex, pass mode=\"pattern\".")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Classify each whole query so that literal names, paths and prose reach
    /// their intended search modes even when they contain pattern syntax.
    const CORPUS: &[(QueryKind, &[&str])] = &[
        // A glob as a whole, one word or several.
        (
            QueryKind::Glob,
            &[
                "**/merge_*.go",
                "routers/api/v1/repo/*_test.go",
                "web_src/js/**/*.vue",
                "*.{ts, tsx}",
                "*.rs *.toml",
                "src/*.rs tests/*.rs",
                "*.md",
                "**/*.test.ts",
                "docs/**",
                "src/**/mod.rs",
                "crates/*/Cargo.toml",
                "*_test.go",
                "**/migrations/*.sql",
                "packages/*/src/index.{js,ts}",
                "test_*.py",
                "app/**/page.tsx",
                ".github/workflows/*.yml",
            ],
        ),
        // A regex as a whole: marks only a regex has, in a query that reads as code. Several were sent to a ranked search because they hold three plain words, end in a quantifier, or start with a question word.
        (
            QueryKind::Regex,
            &[
                "\\bTODO",
                "\\bfoo{2}",
                "Error\\S",
                "(,|;)",
                "^Error$",
                "foo{2,4}",
                "^https://example\\.com/\\d+$",
                "func IsErr\\w+NotExist\\(",
                "globallock\\.(Lock|TryLock)AndDo\\(",
                "setting\\.Service\\.Disable\\w+",
                "http\\.Status(Teapot|Locked|TooManyRequests)",
                "handle_(upload|download)\\b",
                "pub async fn \\w+\\(",
                "export default function \\w+\\(",
                "func IsErr\\w+NotExist\\(?",
                "let (mut )?\\w+?",
                "where \\w+ = \\d+",
                "when \\w+\\(",
                "is \\w+\\(",
                "pub fn .*_handler",
                "^func [A-Z][a-zA-Z]+",
                "fn foo|fn bar",
                "(?i)error handler",
                "(?m)^pub fn",
                "foo \\* bar",
                "fn [a-z_]+",
                "struct Foo \\{",
                "error \\W+ code",
                "((a)|b) foo",
                "foo.*",
                "foo\\.bar",
                "foo\\[0\\]",
                "TODO\\(.*\\)",
                "^import .* from",
                "console\\.(log|warn|error)\\(",
                "\\bunsafe\\b",
                "fn \\w+_test\\(",
                "class \\w+Controller",
                "v\\d+\\.\\d+\\.\\d+",
                "(GET|POST) /api/v\\d+",
                "err(or)?_code",
                "^#\\[derive\\(",
                "use std::.*;$",
                "[A-Z]{3}-\\d+",
                "#\\[cfg\\(test\\)\\]",
            ],
        ),
        // One pair of quotes around the whole query.
        (
            QueryKind::Quoted,
            &[
                "\"pull request is not mergeable\"",
                "'connection reset by peer'",
                "\"handle_upload\"",
                "\"where is this used\"",
                "`cargo build --release`",
                "\"TODO: remove\"",
                "'*.rs'",
                // An escaped quote inside is part of the literal.
                "\"log \\\"file\\\" missing\"",
                "'it\\'s not mergeable'",
            ],
        ),
        // One word to find as it is written. A Windows path, a URL and a code expression are not patterns, whatever marks they hold.
        (
            QueryKind::Symbol,
            &[
                "this.destroy$",
                "store.user$",
                // `?.` is optional chaining as often as a glob (`data?.json`).
                "file?.rs",
                "destroy$",
                "users$",
                "isLoading$",
                "parse_config()?",
                "[data-testid]",
                "[aria-label]",
                "dp[i-1]",
                "app/[user-id]/page.tsx",
                "*args",
                "**kwargs",
                "data?.json",
                "App\\Services",
                // A bar between two names in one word is a union type as often
                // as an alternation (`string|number`): a name to find as it is.
                "foo|bar",
                // A bracket of letters is a file name as often as a class:
                // `[id].tsx`, `[slug].rs` (routes named by their parameter).
                "[ab].rs",
                "\\\\server\\share\\src.rs",
                "目录配置.rs",
                "IsMergeStyleAllowed",
                "CheckPullMergeable",
                "GetUserByName",
                "DeleteRepositoryDirectly",
                "ErrUserNotExist",
                "getPullWorkingLockKey",
                "MergeRequiredContextsCommitStatus",
                "ComputeBlobHash",
                "X-Gitea-Signature",
                "repo.pulls.merge_conflict",
                "DISABLE_REGISTRATION",
                "routers/web/repo/pull.go",
                "settings.service.disable_registration",
                "@types/node",
                "C:\\work\\data",
                "src\\domains\\search.rs",
                "https://example.com/api?foo=bar",
                "foo?.bar",
                "a?b:c",
                "foo(bar)",
                "array[0]",
                "src/app/[id]/page.tsx",
                "std::fmt::Display(x)",
                "C++",
                "a+b",
                "string|number",
                "{0, 1}",
                "handle_upload",
                "parse_config",
                "sha256_hex",
                "HTTP_PROXY",
                "user.email",
                "Vec<String>",
                "tokio::spawn",
                "crates/mcp-tools/src/domains/search.rs",
                "package.json",
                "README.md",
                "node_modules/.bin/tsc",
                "D:\\repos\\app\\src\\main.rs",
                "..\\..\\lib\\util.js",
                "http://localhost:3000/health",
                "git@github.com:org/repo.git",
                "@scope/pkg",
                "process.env.NODE_ENV",
                "self.client.post",
                "Option<&str>",
                "Content-Type",
                "ERR_CONNECTION_REFUSED",
                "E0425",
                "useEffect",
                "__init__",
                "main.rs:42",
                "0xDEADBEEF",
                "$HOME/.config",
                "users[0].name",
                "a::b::c",
                "i18n",
                "utf8",
                "OAuth2",
                "k8s.io/api",
                "foo_bar_baz",
                "getUserById",
            ],
        ),
        // One word of prose. A hyphenated lowercase word can be a concept or a header name; nothing in its form says which, so it is searched by meaning and by text together.
        (
            QueryKind::Word,
            &[
                "café",
                "island",
                "rate-limiting",
                "end-to-end",
                "real-time",
                "multi-tenant",
                "read-only",
                "blue-green",
                "auto-complete",
                "server-side",
                "e.g.",
                "v1.2",
                "authentication",
                "upload",
                "billing",
                "retry",
                "pagination",
                "webhooks",
                "caching",
                "logging",
                "middleware",
                "1.0.136",
                "i.e.",
                "x-request-id",
            ],
        ),
        // A question or a request in words, with a glob, a regex fragment or a question mark inside it or not, and text written without spaces.
        (
            QueryKind::Sentence,
            &[
                "ระบบจัดเก็บข้อมูล",
                "上传API限制在哪里检查",
                "where is the retry budget enforced in **/*.rs",
                "how does the router match /api/* paths?",
                "what calls handle_(upload|download) in the worker",
                "is the size limit checked before foo.*bar runs",
                "how does the ? operator propagate errors in rust",
                "does foo? or bar? trigger retry logic",
                "how does error handling work for a|b flags",
                "how are {1,2} retries configured in client",
                "where do we parse path ending in $",
                "what does handle_upload(req) return on timeout",
                "where is handle_upload called in src/api/routes.rs",
                "how does 'retry' interact with handle_upload",
                "上传大小限制在哪里检查",
                "アップロードサイズ制限はどこで確認されますか",
                "(where is the retry budget enforced in **/*.rs)",
                "where is the upload size limit checked",
                "who is allowed to see a private codebase",
                "how much of a project is written in each programming tongue",
                "where are webhook payloads signed before they are delivered",
                "where does the pre-receive hook reject a push to a protected branch",
                "where is a user's password hashed when it is changed",
                "where does a pull request get checked for merge conflicts",
                "where is an API request authenticated from an access token",
                "where are repository zip and tarball downloads generated",
                "where is the LFS batch API request handled",
                "where are scheduled cron tasks registered",
                "where is the default branch of a repository changed",
                "how do we rotate the signing keys?",
                "why does the worker retry failed jobs forever",
                "which module owns the billing webhooks",
                "can a guest user create a project",
                "explain how the session cache is invalidated",
                "show me where uploads are validated",
                "find the code that sends the welcome email",
                "how is the JWT verified on each request",
                "what happens when the database connection drops",
                "does the scheduler run on every node?",
                "where do we decide which region a tenant lives in",
                "is there a limit on the number of api keys",
                "how are migrations applied in production",
                "¿dónde se valida el tamaño del archivo subido?",
                "업로드 크기 제한은 어디에서 확인합니까",
                "what is the S3 API",
                "how does auth work",
                "list the places that read the feature flags",
            ],
        ),
        // Several words with code among them: copied errors and log lines, signatures, commands, a short question around a symbol, code expressions with bars and brackets.
        (
            QueryKind::CodePhrase,
            &[
                "private destroy$",
                "let x = foo()?;",
                "const x: string|undefined",
                "function foo(x: string|number)",
                ".map_err(|e| e.to_string())?",
                "return dp[n-1]",
                "ERROR failed to connect to database",
                "pub async fn execute",
                "impl SearchTool for Handler",
                "type CheckPullMergeable struct",
                "handle_upload retry budget",
                "repo.pulls.merge_conflict error message",
                "unable to parse the provided WATCHDOG_USEC",
                "check (a | b) flags",
                "error in foo(bar | baz)",
                "if (a || b)",
                "return (x || y)",
                "return (a || b);",
                "windows path C:\\work\\data",
                "project_files(\"/projects/{1}/files\" tests",
                "foo*(bar baz qux",
                "\"foo\" or \"bar\"",
                "\"retry\" and \"timeout\" in \"client\"",
                "panic: runtime error: index out of range [5] with length 3",
                "TypeError: Cannot read properties of undefined (reading 'map')",
                "thread 'main' panicked at src/main.rs:10:5",
                "WARN  retrying request attempt=3",
                "fn main() {",
                "SELECT id FROM users WHERE email = $1",
                "npm ERR! code ELIFECYCLE",
                "Traceback (most recent call last):",
                "let mut buf = Vec::new();",
                "git push origin main",
                "docker compose up -d",
                "HTTP 429 Too Many Requests",
                "exit status 137",
                "expected `;`, found `}`",
                "undefined reference to `pthread_create'",
                "README install section",
                "TODO remove after migration",
                "are handle_(upload|download) called",
                "do foo_(a|b) run",
                "did foo\\.bar fail",
                "(see **/*.rs for details",
            ],
        ),
        // Plain words that do not ask by their form: a concept described in words, or a message copied from a screen. Sentences in languages whose question words are not known here are among them.
        (
            QueryKind::ProsePhrase,
            &[
                "pull request is not mergeable",
                "connection reset by peer",
                "cannot borrow as mutable",
                "Not allowed to push to protected branch",
                "token is required",
                "user should have a permission to write to the target branch",
                "This account is prohibited from signing in",
                "branch is protected",
                "swap in a new binary without cutting off people who are mid-request",
                "turn :smile: style text into a picture",
                "stop two processes from landing the same change at the same time",
                "shrink an uploaded profile picture",
                "figure out what kind of file something is from its first bytes",
                "throw away old CI output after a while",
                "recover a line of work that somebody removed by accident",
                "prove a change was really written by the person it claims",
                "upload size limit",
                "retry budget",
                "rate limiting for api tokens",
                "password reset email",
                "permission denied",
                "file not found",
                "invalid credentials",
                "session expired",
                "error handling",
                "login page layout",
                "background job scheduler",
                "feature flag rollout",
                "no such file or directory",
                "access token refresh flow",
                "delete account confirmation dialog",
                "error handling for uploads in src/**/*.ts files",
                "wie wird das Passwort gehasht, wenn es geändert wird",
                "comment les sessions sont-elles invalidées après la déconnexion",
                "где проверяется лимит размера загрузки",
            ],
        ),
        // Asks by its form who calls a named symbol: an identifier, a path
        // or a `Type.method`.
        (
            QueryKind::Callers,
            &[
                "who calls CheckPullMergeable",
                "who calls IsMergeStyleAllowed",
                "who calls getPullWorkingLockKey",
                "callers of handleUpload",
                "usages of parse_config()",
                "who calls IsUserMergeWhitelisted",
                "who calls MergeRequiredContextsCommitStatus",
                "who calls SanitizeRefPattern",
                "who calls AddDeletePRBranchComment",
                "who calls DeleteRepositoryDirectly",
                "what calls getPullWorkingLockKey",
                "where is CheckPullMergeable called",
                "where is `parse_config()` used",
                "who calls scope::deduplicate_results",
                "callers of PullRequest.LoadIssue",
                "what calls Repository.GetBranch?",
                "who calls services/pull/check.go::CheckPullMergeable",
            ],
        ),
        // Asks by its form what changing a named symbol breaks.
        (
            QueryKind::Impact,
            &[
                "what breaks if I change CheckPullMergeable",
                "what breaks if I change processAvatarImage",
                "what breaks if I change IsUserMergeWhitelisted",
                "what breaks if I change ComputeBlobHash",
                "what breaks if I change GenerateRandomAvatar",
                "what breaks if I change SetRepoDefaultBranch",
                "impact of changing ComputeBlobHash",
                "what depends on SetRepoDefaultBranch()",
                "what breaks if I change models::repo::get_branch",
                "what would break if I change User.IsAdmin",
                "what depends on models/repo/avatar.go::processAvatarImage",
                "What breaks if I change the signature of CheckPullMergeable?",
                "what breaks if I change models/repo/repo_unit.go::IsMergeStyleAllowed",
            ],
        ),
    ];

    #[test]
    fn every_labelled_query_is_classified_as_labelled() {
        let mut total = 0;
        let mut wrong = Vec::new();
        for (kind, queries) in CORPUS {
            for query in *queries {
                total += 1;
                let got = query_kind(query);
                if got != *kind {
                    wrong.push(format!("{query:?}: {got:?}, labelled {kind:?}"));
                }
            }
        }
        assert!(total >= 250, "{total} labelled queries");
        // Every query once, and every kind with enough examples that removing
        // one group of them fails this test.
        let mut all: Vec<&str> = CORPUS
            .iter()
            .flat_map(|(_, queries)| queries.iter().copied())
            .collect();
        all.sort_unstable();
        let before = all.len();
        all.dedup();
        assert_eq!(all.len(), before, "a query is labelled twice");
        for (kind, least) in [
            (QueryKind::Symbol, 60),
            (QueryKind::Sentence, 45),
            (QueryKind::CodePhrase, 35),
            (QueryKind::Callers, 15),
            (QueryKind::Impact, 10),
            (QueryKind::Regex, 38),
            (QueryKind::ProsePhrase, 35),
            (QueryKind::Word, 22),
            (QueryKind::Glob, 17),
            (QueryKind::Quoted, 9),
        ] {
            let count = CORPUS
                .iter()
                .filter(|(labelled, _)| *labelled == kind)
                .map(|(_, queries)| queries.len())
                .sum::<usize>();
            assert!(
                count >= least,
                "{kind:?}: {count} examples, at least {least}"
            );
        }
        assert!(
            wrong.is_empty(),
            "{} of {total} wrong:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }

    /// Prose that holds the words of a structure question around anything
    /// but one named symbol is not one.
    #[test]
    fn prose_with_the_words_of_a_structure_question_is_not_one() {
        for query in [
            "who calls the support line on weekends",
            "who calls support",
            "callers of the billing API",
            "what depends on the weather",
            "what breaks if I change the logo colour",
            "impact of changing the release schedule",
            "where is the upload called",
            "what calls handle_(upload|download) in the worker",
            "where is handle_upload called in src/api/routes.rs",
            "who calls Login",
            // "Uses" and "depends on" ask about a function only when it is
            // written as code: a qualified id, `name()` or `Type.method`.
            "usages of parse_config",
            "what depends on SetRepoDefaultBranch",
            "what depends on `processAvatarImage`",
            // Files, settings, dependencies and products are no functions.
            "who uses README",
            "what depends on DockerFile",
            "where is API_KEY used",
            "usages of HTTP_PROXY",
            "what depends on OpenSSL",
            "who uses IPv6",
            "what uses OAuth2",
            "impact of changing MAX_RETRIES",
            "what depends on App.test.ts",
            "where is App.spec.js used",
            "who calls config.go",
        ] {
            assert!(
                !matches!(query_kind(query), QueryKind::Callers | QueryKind::Impact),
                "{query}"
            );
        }
        // A structure question names its symbol as the graph knows it.
        assert_eq!(
            query_kind("who calls Repository.GetBranch"),
            QueryKind::Callers
        );
        // The graph's own id of one function, `path/to/file::name`, is a
        // structure question about that function.
        assert_eq!(
            structure_question("who calls services/pull/check.go::CheckPullMergeable"),
            Some(StructureQuestion {
                ask: StructureAsk::Callers,
                symbol: "CheckPullMergeable".to_string(),
                qualifier: Some("services/pull/check.go".to_string()),
            })
        );
        assert_eq!(
            structure_question("who calls store/repo.go::Repo.Save"),
            Some(StructureQuestion {
                ask: StructureAsk::Callers,
                symbol: "Repo.Save".to_string(),
                qualifier: Some("store/repo.go".to_string()),
            })
        );
        // A root file's method id.
        assert_eq!(
            structure_question("who calls main.go::Repo.Save"),
            Some(StructureQuestion {
                ask: StructureAsk::Callers,
                symbol: "Repo.Save".to_string(),
                qualifier: Some("main.go".to_string()),
            })
        );
        for query in [
            "who calls store/repo.go::a.b.c",
            "who calls store/repo.go::.Save",
            "who calls /etc/passwd::Save",
            "who calls src/api routes.rs::Save",
            "who calls src/api/::Save",
        ] {
            assert_eq!(structure_question(query), None, "{query}");
        }
    }

    #[test]
    fn empty_and_blank_queries_are_empty() {
        assert_eq!(classify_query(""), QueryKind::Empty);
        assert_eq!(classify_query("   "), QueryKind::Empty);
    }

    /// Text that holds the marks of a pattern and was not taken for one says
    /// so in a line; a pattern, quoted text and plain text say nothing.
    #[test]
    fn text_with_pattern_marks_says_how_to_ask_for_a_pattern() {
        for query in [
            "where is the retry budget enforced in **/*.rs",
            "is the size limit checked before foo.*bar runs",
            "check (a|b) flags in the request parser",
            "did foo\\.bar fail",
            "(see **/*.rs for details",
            // Searched as names (each reads as code as often), with the way
            // to ask for the pattern.
            "get(_mut)?",
            "[a-zA-Z]",
            "src/mod?.rs",
            "file?.rs",
        ] {
            assert!(searched_as_text_hint(query).is_some(), "{query}");
        }
        for query in [
            "**/merge_*.go",
            "func IsErr\\w+NotExist\\(",
            "\"*.rs\"",
            "where is the upload size limit checked",
            "C:\\work\\data",
            "https://example.com/api?foo=bar",
            "handle_upload",
            "how do we rotate the signing keys?",
        ] {
            assert_eq!(searched_as_text_hint(query), None, "{query}");
        }
    }
}
