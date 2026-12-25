use super::*;
use tempfile::TempDir;

/// A home folder with a repository in it, and a command's folder in that.
struct Home {
    _scratch: TempDir,
    path: PathBuf,
    repo: PathBuf,
    folder: PathBuf,
}

impl Home {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().canonicalize().unwrap().join("home");
        let repo = path.join("work/repo");
        let folder = repo.join("pkg/a");
        std::fs::create_dir_all(&folder).unwrap();
        Self {
            _scratch: scratch,
            path,
            repo,
            folder,
        }
    }

    fn write(&self, file: &str, text: impl AsRef<[u8]>) {
        let path = self.path.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn place(&self) -> PathBuf {
        self.path.join(".contextstream/versions")
    }

    fn copied(&self) -> Option<PathBuf> {
        copied(&self.folder, &self.repo, &self.place())
    }
}

/// The files under `folder` with their texts, in order.
fn files_under(folder: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(one) = folders.pop() {
        for entry in std::fs::read_dir(one).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let name = path.strip_prefix(folder).unwrap().to_str().unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            found.push((name.replace('\\', "/"), text));
        }
    }
    found.sort();
    found
}

fn listed(files: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = |(name, text): &(&str, &str)| (name.to_string(), text.to_string());
    files.iter().map(owned).collect()
}

#[test]
fn a_file_of_plain_versions_is_given_as_it_is() {
    for (file, text) in [
        ("rust-toolchain", "nightly-2026-01-01\n"),
        ("rust-toolchain", "1.95.0"),
        (
            "rust-toolchain.toml",
            "# See https://example.com/x\n[toolchain]\nchannel = \"1.95.0\" # path\n\
             components = [\n  \"rustfmt\",\n  'clippy',\n]\nprofile = \"minimal\"\n",
        ),
        (
            ".tool-versions",
            "nodejs 22.1.0 # /x\n\njava temurin-21.0.5+11\npython 3.13.1 3.12.8 system\n",
        ),
        (".nvmrc", "lts/jod\n"),
        (".nvmrc", "lts/*"),
        (".node-version", ">=22 <23\r\n"),
        (".python-version", "3.12\nmy-env\n"),
        (".python-versions", "~3.12.1\n"),
        (".bun-version", "1.4.5"),
        (".ruby-version", "ruby-3.4.1\n"),
        (
            "mise.toml",
            "# versions\n[tools]\nnode = \"22\"\npython = [\"3.13\", '3.12']\n",
        ),
        (".mise.toml", "[tools]\ngo = \"1.25.4\"\n"),
        (".prototools", "node = \"22.1.0\"\nnpm = \"bundled\"\n"),
    ] {
        assert_eq!(plain(file, text).as_deref(), Some(text), "{file}");
    }
}

#[test]
fn a_file_that_holds_more_is_not_given() {
    for (file, text) in [
        ("rust-toolchain.toml", "[toolchain]\npath = \"/x/rust\"\n"),
        ("rust-toolchain.toml", "[toolchain]\npath = \"rust\"\n"),
        ("rust-toolchain.toml", "[toolchain]\n\"path\" = \"rust\"\n"),
        ("rust-toolchain", "toolchain = { path = \"rust\" }\n"),
        ("rust-toolchain", "toolchain.path = \"rust\"\n"),
        // An old form, and ways to hide a word.
        ("rust-toolchain", "/x/rust\n"),
        (
            "rust-toolchain.toml",
            "[toolchain]\n\"p\\u0061th\" = \"x\"\n",
        ),
        (
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1#\"\npath = \"x\"\n",
        ),
        (".tool-versions", "nodejs path:/x/node\n"),
        (".tool-versions", "nodejs path:~/x\n"),
        (".tool-versions", "nodejs ~root\n"),
        (".tool-versions", "nodejs {{ exec(command='x') }}\n"),
        (".tool-versions", "nodejs 22\npython ref:main\n"),
        (".python-version", "../../x/python\n"),
        (".ruby-version", "..\n"),
        (".bun-version", "path:./x\n"),
        (".nvmrc", "lts/../x\n"),
        ("mise.toml", "[tools]\nnode = \"path:./x\"\n"),
        ("mise.toml", "[tools]\nnode = \"2#/../../x\"\n"),
        (
            "mise.toml",
            "[tools]\nnode = { version = \"22\", postinstall = \"x\" }\n",
        ),
        ("mise.toml", "[tools]\nnode.version = \"22\"\n"),
        ("mise.toml", "[env]\n_.source = \"./env.sh\"\n"),
        ("mise.toml", "[ env ]\nNODE_OPTIONS = \"x\"\n"),
        (
            "mise.toml",
            "[tools]\nnode = \"22\"\n[env]\nPATH = \"bin\"\n",
        ),
        ("mise.toml", "[tools]\nnode = \"22\"\n[env]\n"),
        (
            "mise.toml",
            "[env]\nLD_PRELOAD = \"x\"\n[tools]\nnode = \"22\"\n",
        ),
        ("mise.toml", "env.NODE_OPTIONS = \"x\"\n"),
        ("mise.toml", "node = \"22\"\n"),
        (".mise.toml", "[hooks]\nenter = \"x\"\n"),
        (".prototools", "[plugins]\nnode = \"x\"\n"),
        (
            ".prototools",
            "node = \"22\"\n[env]\nNODE_OPTIONS = \"x\"\n",
        ),
        (".prototools", "plugins.node = \"x\"\n"),
        ("package.json", "{\"volta\": "),
    ] {
        assert_eq!(plain(file, text), None, "{file} {text}");
    }
}

#[test]
fn of_a_json_file_the_versions_alone_are_given() {
    for (file, text, given) in [
        (
            "global.json",
            r#"{"sdk": {"version": "10.0.100", "rollForward": "latestMinor", "allowPrerelease": false,
                "paths": [".sdk"], "errorMessage": "x"}, "msbuild-sdks": {"X": "1.0.0"}}"#,
            r#"{"sdk": {"version": "10.0.100", "rollForward": "latestMinor", "allowPrerelease": false}}"#,
        ),
        (
            "global.json",
            r#"{"sdk": {"version": "../x"}}"#,
            r#"{"sdk": {}}"#,
        ),
        (
            "package.json",
            r#"{"name": "x", "scripts": {"test": "x"}, "volta": {"node": "22.1.0", "extends": "../x.json"},
                "engines": {"node": "^22.1.0 || >= 24", "npm": "please ask!"}}"#,
            r#"{"volta": {"node": "22.1.0"}, "engines": {"node": "^22.1.0 || >= 24"}}"#,
        ),
        (
            "package.json",
            r#"{"volta": {"node": ["22"], "pnpm": "path:./x"}, "engines": "22"}"#,
            r#"{"volta": {}}"#,
        ),
        // A manager looks no further up than the first file, whatever it says.
        ("package.json", r#"{"name": "x"}"#, "{}"),
        ("package.json", "[]", "{}"),
    ] {
        let said: Value = serde_json::from_str(&plain(file, text).unwrap()).unwrap();
        assert_eq!(
            said,
            serde_json::from_str::<Value>(given).unwrap(),
            "{text}"
        );
    }
}

#[test]
fn the_copies_stand_as_the_folders_do_and_nothing_else_is_there() {
    let home = Home::new();
    home.write("work/.tool-versions", "nodejs 22.1.0\n");
    home.write("work/repo/package.json", r#"{"name": "x", "scripts": {}}"#);
    home.write("work/repo/.ruby-version", "3.4.1\n");
    home.write("work/repo/pkg/a/.nvmrc", "22\n");
    // What a repository may bring along beside them.
    for file in [
        "work/repo/own",
        "work/repo/.node-version/own",
        "work/repo/.volta/hooks.json",
        "work/repo/mise.local.toml",
        "work/repo/.config/mise/config.toml",
        "work/repo/pkg/a/.rbenv-vars",
        "work/repo/pkg/a/.java-options",
        "work/repo/pkg/a/package.json.bak",
        "work/other/.nvmrc",
    ] {
        home.write(file, "x\n");
    }
    home.write("work/repo/mise.toml", "[env]\nX = \"x\"\n");
    let asked_in = home.copied().unwrap();
    // The folder `pkg` names nothing, so it has none.
    let top = asked_in.ancestors().nth(2).unwrap();
    assert_eq!(asked_in, top.join("in/in"));
    assert_eq!(top.parent(), Some(home.place().as_path()));
    assert_eq!(
        files_under(&home.place()),
        listed(&[
            ("versions/.tool-versions", "nodejs 22.1.0\n"),
            ("versions/in/.ruby-version", "3.4.1\n"),
            ("versions/in/in/.nvmrc", "22\n"),
            ("versions/in/package.json", "{}"),
        ])
        .into_iter()
        .map(|(name, text)| {
            let digest = top.file_name().unwrap().to_str().unwrap();
            (name.replace("versions/", &format!("{digest}/")), text)
        })
        .collect::<Vec<_>>()
    );
}

/// Some managers keep a note of every folder they are asked in, so the same versions
/// are always asked about in the same one.
#[test]
fn the_same_versions_have_one_folder() {
    let home = Home::new();
    home.write("work/repo/.nvmrc", "22\n");
    let first = home.copied().unwrap();
    let before = first.join(".nvmrc").metadata().unwrap().modified().unwrap();
    assert_eq!(home.copied().as_ref(), Some(&first));
    let after = first.join(".nvmrc").metadata().unwrap().modified().unwrap();
    assert_eq!(before, after, "it is made once");

    // The same file in another folder is another question.
    home.write("work/repo/pkg/a/.nvmrc", "22\n");
    let second = home.copied().unwrap();
    assert_ne!(first, second);
    home.write("work/repo/pkg/a/.nvmrc", "24\n");
    let third = home.copied().unwrap();
    assert_ne!(second, third);
    assert_eq!(files_under(&first), listed(&[(".nvmrc", "22\n")]));
    assert_eq!(files_under(&third), listed(&[(".nvmrc", "24\n")]));
    assert_eq!(std::fs::read_dir(home.place()).unwrap().count(), 3);

    // Whatever became of it, it holds what its name says when a tool is asked there.
    std::fs::write(third.join(".nvmrc"), "path:/x\n").unwrap();
    std::fs::remove_file(third.parent().unwrap().join(".nvmrc")).unwrap();
    assert_eq!(home.copied().as_ref(), Some(&third));
    assert_eq!(
        files_under(third.parent().unwrap()),
        listed(&[(".nvmrc", "22\n"), ("in/.nvmrc", "24\n")])
    );
}

#[test]
fn the_persons_own_folders_and_the_repository_are_no_part_of_it() {
    let home = Home::new();
    // Nothing is named.
    assert_eq!(home.copied(), None);
    // What stands above our own folder a tool finds from there by itself.
    home.write(".tool-versions", "nodejs path:/x\n");
    home.write(".nvmrc", "20\n");
    assert_eq!(home.copied(), None);
    assert!(files_under(&home.place()).is_empty());
    // A home folder that is the repository has no place outside of it.
    home.write("work/repo/.nvmrc", "22\n");
    assert_eq!(copied(&home.folder, &home.path, &home.place()), None);
    assert!(files_under(&home.place()).is_empty());
    // A folder that is not there, or a place that cannot be made.
    let missing = home.path.join("missing");
    assert_eq!(copied(&missing, &home.repo, &home.place()), None);
    let file = home.path.join(".nvmrc/versions");
    assert_eq!(copied(&home.folder, &home.repo, &file), None);
}

#[cfg(unix)]
#[test]
fn what_is_no_plain_file_is_neither_given_nor_waited_for() {
    use std::os::unix::ffi::OsStrExt as _;
    let home = Home::new();
    let pipe = std::ffi::CString::new(home.repo.join(".nvmrc").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    std::fs::create_dir(home.repo.join(".node-version")).unwrap();
    std::os::unix::fs::symlink("nowhere", home.repo.join(".go-version")).unwrap();
    home.write("work/repo/.ruby-version", b"3.4\xff\n");
    home.write("work/repo/.tool-versions", "x\n".repeat(1 << 19));
    home.write("work/repo/.bun-version", "x\n".repeat((1 << 19) + 1));
    std::os::unix::fs::symlink("pkg/named", home.repo.join(".python-version")).unwrap();
    home.write("work/repo/pkg/named", "3.12\n");
    // In a thread of its own, so that waiting for the pipe is a failure and no end.
    let (say, said) = std::sync::mpsc::channel();
    let (folder, repo, place) = (home.folder.clone(), home.repo.clone(), home.place());
    std::thread::spawn(move || say.send(copied(&folder, &repo, &place)));
    let asked_in = said
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("it waited for the pipe")
        .unwrap();
    let names: Vec<_> = files_under(&asked_in)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, [".python-version", ".tool-versions"]);
}

#[cfg(unix)]
#[test]
fn rustup_is_known_by_its_file_or_by_where_it_stands() {
    use std::os::unix::fs::symlink;
    let home = Home::new();
    let cargo_home = home.path.join(".cargo");
    for file in [
        "installed/rustup",
        "installed/mise",
        "installed/ld.lld",
        ".cargo/bin/rustc",
        "other/bin/rustc",
        "other/bin/rustup",
    ] {
        home.write(file, "x");
    }
    let at = |file: &str| home.path.join(file);
    symlink("rustup", at("installed/rustc")).unwrap();
    symlink("mise", at("installed/node")).unwrap();
    symlink("installed/rustup", at("rustup-init")).unwrap();
    let is_it = |file: &str, cargo_home| rustup_finds_names(&at(file), cargo_home, &home.folder);
    assert!(is_it("installed/rustc", None));
    assert!(is_it("installed/rustup", None));
    for other in ["installed/node", "installed/mise", "installed/ld.lld"] {
        assert!(!is_it(other, Some(&cargo_home)), "{other}");
    }
    assert!(!is_it("missing", Some(&cargo_home)));
    // A hard link, as rustup made them before: it stands beside rustup in Cargo's folder.
    assert!(!is_it(".cargo/bin/rustc", Some(&cargo_home)));
    home.write(".cargo/bin/rustup", "x");
    assert!(is_it(".cargo/bin/rustc", Some(&cargo_home)));
    assert!(!is_it(".cargo/bin/rustc", None));
    assert!(!is_it("other/bin/rustc", Some(&cargo_home)));
}

#[test]
fn rustup_is_asked_in_the_folder_only_where_it_finds_names() {
    let home = Home::new();
    home.write("installed/rustup", "x");
    let rustup = home.path.join("installed/rustup");
    let finds_names = || rustup_finds_names(&rustup, None, &home.folder);
    assert!(finds_names(), "there is no file at all");
    for file in [
        "work/repo/pkg/a/rust-toolchain",
        "work/repo/rust-toolchain.toml",
        "work/rust-toolchain.toml",
        "rust-toolchain",
    ] {
        home.write(file, "[toolchain]\nchannel = \"1.95.0\"\n");
        assert!(finds_names(), "{file}");
        home.write(file, "[toolchain]\npath = \"x\"\n");
        assert!(!finds_names(), "{file}");
        home.write(file, b"1.95.0\xff\n");
        assert!(!finds_names(), "{file} cannot be read");
        std::fs::remove_file(home.path.join(file)).unwrap();
        std::fs::create_dir(home.path.join(file)).unwrap();
        assert!(!finds_names(), "{file} is a folder");
        std::fs::remove_dir(home.path.join(file)).unwrap();
        assert!(finds_names(), "{file} is gone");
    }
    assert!(!rustup_finds_names(
        &rustup,
        None,
        &home.path.join("missing")
    ));
}
