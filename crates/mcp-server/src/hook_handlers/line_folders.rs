//! The folder each command of a typed shell line runs in.
//!
//! A session is in one folder and works in many: `cd ../other && npx tsc`,
//! `(cd web && npm test)`. Where a check is better run, and how long it takes,
//! is known per checkout, so the hook has to know which one a check is of. It
//! reads the line before the shell runs it, command by command, and follows
//! each change of folder it can be certain of, as long as what stands before it
//! goes well:
//!
//! * `cd` and `pushd` with one literal word (quoted or not; relative, absolute
//!   or from `~`), `cd` alone, and `cd -`;
//! * until the shell it stands in ends: a `( … )`, a pipeline, a list put in
//!   the background with `&`.
//!
//! After any other change (a name with a variable or a substitution in it,
//! `popd`, a `cd` inside an `if` or a loop, one that runs only when something
//! failed) the folder is not known until the next `cd` to an absolute one. A
//! check typed there is taken for one of the session's folder, as every check
//! was before the line's folders were followed.

use std::path::{Component, Path, PathBuf};

/// Where a shell is, as far as the line tells.
#[derive(Debug, Clone, Default)]
struct Place {
    /// `None`: it changed in a way the line does not tell.
    folder: Option<PathBuf>,
    /// Where it was before the last change: `cd -` goes back there.
    before: Option<PathBuf>,
}

/// What holds commands of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    /// `( … )`
    Parens,
    /// `{ … }`
    Braces,
    /// An `if` or a loop.
    Block,
}

/// A group that is open, and what to go back to at its end.
#[derive(Debug)]
struct Open {
    group: Group,
    /// Where it began.
    place: Place,
    list: Place,
    /// It runs in a shell of its own: a `( … )`, and any that a pipe feeds.
    own_shell: bool,
    /// What it holds may not run: an `if`, a loop, a `{ … }` behind `||`.
    uncertain: bool,
}

/// The folder of each command of a line, followed from one to the next.
#[derive(Debug)]
pub(super) struct LineFolders<'a> {
    session: &'a Path,
    home: Option<&'a Path>,
    now: Place,
    /// Where the list being read (`a && b || c`) began: a `&` at its end puts
    /// all of it in a shell of its own.
    list: Place,
    /// Where the command or group just read began: a pipe behind it gave it a
    /// shell of its own.
    began: Option<Place>,
    /// A pipe feeds the next command or group: it runs in a shell of its own.
    fed: bool,
    /// The last separator joins what follows it to the list (`&&`, `||`).
    joined: bool,
    /// The next command or group runs only when the one before it failed.
    after_failure: bool,
    open: Vec<Open>,
}

impl<'a> LineFolders<'a> {
    /// The folders of a line typed in `session`; `~` is `home`.
    pub(super) fn from(session: &'a Path, home: Option<&'a Path>) -> Self {
        let place = Place {
            folder: Some(session.to_path_buf()),
            before: None,
        };
        Self {
            session,
            home,
            now: place.clone(),
            list: place,
            began: None,
            fed: false,
            joined: false,
            after_failure: false,
            open: Vec::new(),
        }
    }

    /// [`LineFolders::from`], with `untold` for each folder the line does not tell.
    #[cfg(test)]
    pub(super) fn with_untold(session: &'a Path, home: &'a Path, untold: &'a Path) -> Self {
        Self {
            session: untold,
            ..Self::from(session, Some(home))
        }
    }

    /// The folder the next command runs in; the session's where the line does not tell.
    pub(super) fn here(&self) -> &Path {
        self.now.folder.as_deref().unwrap_or(self.session)
    }

    /// The word at the head of a command: one that begins or ends an `if` or a
    /// loop does so here, any other changes nothing.
    pub(super) fn keyword(&mut self, word: &str) {
        match word {
            "if" | "while" | "until" | "for" | "select" => self.begins(Group::Block),
            "fi" | "done" => self.ends(Group::Block),
            _ => {}
        }
    }

    /// The `words` of a command as typed, without the ones the shell reads
    /// before it (`then`, `do`, `time`).
    pub(super) fn command(&mut self, words: &[&str]) {
        let fed = std::mem::take(&mut self.fed);
        let after_failure = std::mem::take(&mut self.after_failure);
        self.joined = false;
        self.began = None;
        let Some(change) = change_of(words).filter(|_| !fed) else {
            return;
        };
        let now = if after_failure || !self.is_certain() {
            Place::default()
        } else {
            Place {
                folder: match change {
                    Change::To(folder) => resolved(self.now.folder.as_deref(), &folder),
                    Change::FromHome(rest) => self.home.map(|home| changed(home, &rest)),
                    Change::Back => self.now.before.clone(),
                    Change::NotTold => None,
                },
                before: self.now.folder.clone(),
            }
        };
        self.began = Some(std::mem::replace(&mut self.now, now));
    }

    /// A pipe: what stands before it ran in a shell of its own, and what
    /// follows it does.
    pub(super) fn pipe(&mut self) {
        if let Some(began) = self.began.take() {
            self.now = began;
        }
        self.fed = true;
        self.joined = false;
    }

    /// What stands behind a pipeline (or behind another separator): `;`, a
    /// newline, `&&`, `||`, `&`, `(`, `)`, `{` or `}`.
    pub(super) fn separator(&mut self, separator: &str) {
        // A line that ends with `&&`, `||` or a pipe goes on in the next one.
        if separator == "\n" && (self.joined || self.fed) {
            return;
        }
        match separator {
            "(" => return self.begins(Group::Parens),
            "{" => return self.begins(Group::Braces),
            ")" => return self.ends(Group::Parens),
            "}" => return self.ends(Group::Braces),
            _ => {}
        }
        self.began = None;
        self.fed = false;
        self.joined = matches!(separator, "&&" | "||");
        self.after_failure = separator == "||";
        match separator {
            "&&" | "||" => {}
            "&" => self.now = self.list.clone(),
            _ => self.list = self.now.clone(),
        }
    }

    fn begins(&mut self, group: Group) {
        let fed = std::mem::take(&mut self.fed);
        let after_failure = std::mem::take(&mut self.after_failure);
        self.joined = false;
        self.began = None;
        self.open.push(Open {
            group,
            place: self.now.clone(),
            list: std::mem::replace(&mut self.list, self.now.clone()),
            own_shell: fed || group == Group::Parens,
            uncertain: group == Group::Block || (after_failure && group == Group::Braces),
        });
    }

    fn ends(&mut self, group: Group) {
        if self.open.last().is_none_or(|open| open.group != group) {
            return;
        }
        let open = self.open.pop().expect("one is open");
        self.list = open.list;
        if open.own_shell {
            self.now = open.place.clone();
        }
        self.began = Some(open.place);
        self.joined = false;
    }

    /// Whether what is read runs, once the shell it stands in has begun.
    fn is_certain(&self) -> bool {
        for open in self.open.iter().rev() {
            if open.uncertain {
                return false;
            }
            if open.own_shell {
                break;
            }
        }
        true
    }
}

/// A change of folder, as the words of a command ask for it.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    To(PathBuf),
    /// To this one of the home folder's (an empty one is the home folder itself).
    FromHome(PathBuf),
    Back,
    /// To one the line does not tell.
    NotTold,
}

/// The change of folder a command makes, `None` for a command that makes none.
fn change_of(words: &[&str]) -> Option<Change> {
    let mut words = words.iter().copied().skip_while(|word| is_assignment(word));
    let command = match words.next()? {
        "command" | "builtin" => words.next()?,
        command => command,
    };
    let is_cd = match command {
        "cd" => true,
        "pushd" => false,
        "popd" => return Some(Change::NotTold),
        _ => return None,
    };
    let mut arguments: Vec<&str> = words.collect();
    if arguments.first() == Some(&"--") {
        arguments.remove(0);
    }
    Some(match arguments.as_slice() {
        [] if is_cd => Change::FromHome(PathBuf::new()),
        ["-"] if is_cd => Change::Back,
        [folder] => named(folder).unwrap_or(Change::NotTold),
        _ => Change::NotTold,
    })
}

/// Whether a word is a `NAME=value` in front of a command.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.as_bytes()[0].is_ascii_digit()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

/// The change to the folder a word names, read as the shell reads it. `None`
/// where only the shell can tell which one that is (a variable, a
/// substitution, a pattern, another person's home), and for an option.
fn named(word: &str) -> Option<Change> {
    if word.starts_with(['-', '+']) {
        return None;
    }
    let (word, from_home) = match word.strip_prefix('~') {
        Some("") => ("", true),
        // `~name`, `~+` and `~-` are not this person's home.
        Some(rest) => (rest.strip_prefix('/')?, true),
        None => (word, false),
    };
    let mut folder = String::with_capacity(word.len());
    let mut quote = None;
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), _) if open == c => quote = None,
            (Some('\''), _) => folder.push(c),
            (_, '$' | '`') => return None,
            (_, '\\') => match (quote, chars.next()?) {
                // The shell joins the lines.
                (_, '\n') => {}
                (Some(_), next) if !matches!(next, '$' | '`' | '"' | '\\') => {
                    folder.extend(['\\', next])
                }
                (_, next) => folder.push(next),
            },
            (Some(_), _) => folder.push(c),
            (None, '\'' | '"') => quote = Some(c),
            (None, '*' | '?' | '[' | '{') => return None,
            (None, _) => folder.push(c),
        }
    }
    match (from_home, folder.is_empty()) {
        (true, _) => Some(Change::FromHome(folder.into())),
        (false, false) => Some(Change::To(folder.into())),
        (false, true) => None,
    }
}

/// The folder `to` names, seen from `folder`. `None` for a relative one where
/// `folder` is not known, and for one that names no drive on a system that has
/// drives (`/c/work`, which the shell there reads in its own way).
fn resolved(folder: Option<&Path>, to: &Path) -> Option<PathBuf> {
    if to.is_absolute() {
        Some(changed(Path::new(""), to))
    } else if to.has_root() {
        None
    } else {
        Some(changed(folder?, to))
    }
}

/// Where a change from `folder` to `to` leads, by the names alone, as `cd`
/// reads them: `..` takes the last one away, even where that one is a link.
fn changed(folder: &Path, to: &Path) -> PathBuf {
    let mut at = folder.to_path_buf();
    for part in to.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                at.pop();
            }
            part => at.push(part),
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(folder: &str) -> Option<Change> {
        Some(Change::To(folder.into()))
    }

    fn from_home(folder: &str) -> Option<Change> {
        Some(Change::FromHome(folder.into()))
    }

    #[test]
    fn a_word_is_read_as_the_shell_reads_it() {
        for (word, expected) in [
            ("/srv/api", to("/srv/api")),
            ("web", to("web")),
            ("'/srv/$my api'", to("/srv/$my api")),
            (r#""/srv/my api""#, to("/srv/my api")),
            (r#"/srv/"my api"/web"#, to("/srv/my api/web")),
            (r"/srv/my\ api", to("/srv/my api")),
            (r"/srv/\$api", to("/srv/$api")),
            (r#""/srv/\$api \"a\"""#, to(r#"/srv/$api "a""#)),
            // A backslash before any other letter stays one inside quotes, and is none outside.
            (r#""C:\work""#, to(r"C:\work")),
            (r"C:\work", to("C:work")),
            ("/srv/a\\\npi", to("/srv/api")),
            ("\"/srv/a\\\npi\"", to("/srv/api")),
            ("~", from_home("")),
            ("~/", from_home("")),
            ("~/api", from_home("api")),
            (r#"~/"my api""#, from_home("my api")),
            // A quoted `~` is a folder of that name.
            ("'~/api'", to("~/api")),
            // The shell's to tell, or no folder.
            ("$API", None),
            ("/srv/$API", None),
            (r#""$API/web""#, None),
            ("`pwd`", None),
            (r#""`pwd`""#, None),
            ("$'/srv'", None),
            ("/srv/*", None),
            ("/srv/a?i", None),
            ("/srv/[ab]", None),
            ("/srv/{a,b}", None),
            ("~you", None),
            ("~+/web", None),
            ("-P", None),
            ("+1", None),
            ("''", None),
        ] {
            assert_eq!(named(word), expected, "{word}");
        }
    }

    #[test]
    fn a_change_goes_by_the_names() {
        for (folder, to, expected) in [
            ("/work/app", "web", "/work/app/web"),
            ("/work/app", "./web/", "/work/app/web"),
            ("/work/app", "../other/web", "/work/other/web"),
            ("/work/app", "web/../../api", "/work/api"),
            ("/work/app", "../../../../srv", "/srv"),
            ("/work/app", "/srv/./api/../web", "/srv/web"),
        ] {
            assert_eq!(
                resolved(Some(Path::new(folder)), Path::new(to)),
                Some(PathBuf::from(expected)),
                "{folder}: {to}"
            );
        }
        assert_eq!(resolved(None, Path::new("web")), None);
        assert_eq!(
            resolved(None, Path::new("/srv")),
            Some(PathBuf::from("/srv"))
        );
    }

    /// `/c/work` means `C:\work` to the shell there; no folder is guessed.
    #[cfg(windows)]
    #[test]
    fn a_folder_without_its_drive_is_not_told() {
        assert_eq!(
            resolved(Some(Path::new(r"C:\app")), Path::new("/c/work")),
            None
        );
        assert_eq!(
            resolved(Some(Path::new(r"C:\app")), Path::new("C:/work")),
            Some(PathBuf::from(r"C:\work"))
        );
    }

    #[test]
    fn only_a_change_of_folder_is_one() {
        for (words, expected) in [
            (&["cd", "/srv"][..], to("/srv")),
            (&["cd", "--", "/srv"], to("/srv")),
            (&["cd", "--", "-srv"], Some(Change::NotTold)),
            (&["cd"], from_home("")),
            (&["cd", "-"], Some(Change::Back)),
            (&["cd", "/srv", "api"], Some(Change::NotTold)),
            (&["cd", "-P", "/srv"], Some(Change::NotTold)),
            (&["pushd", "/srv"], to("/srv")),
            (&["pushd"], Some(Change::NotTold)),
            (&["pushd", "-"], Some(Change::NotTold)),
            (&["popd"], Some(Change::NotTold)),
            (&["command", "cd", "/srv"], to("/srv")),
            (&["A=1", "_b2=", "cd", "/srv"], to("/srv")),
            (&["A=1"], None),
            (&["2A=1", "cd", "/srv"], None),
            (&["env", "cd", "/srv"], None),
            (&["command"], None),
            (&["cargo", "test"], None),
            (&[], None),
        ] {
            assert_eq!(change_of(words), expected, "{words:?}");
        }
    }
}
