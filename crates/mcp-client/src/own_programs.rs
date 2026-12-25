//! What a repository brings along for a tool that is only asked its version.
//!
//! A version manager starts the program that the folder it is called in asks
//! for. Mostly that is a version (`node 22`), and the program is one the person
//! installed. But the files that say so may hold a path instead, or a script to
//! run first, and some tools read the project before they have said a word.
//! Asking such a tool for no more than its version then starts something of the
//! repository. People let a check through once for good, so a check must not:
//! [`may_answer`] says where a tool cannot be asked in the repository's folder.
//!
//! Nothing here runs anything. The files are read as text, from the folder the
//! tool would be asked in up to the repository's top, and a sign in one of them
//! is enough: in doubt the tool is asked somewhere else.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

/// The files of version managers that serve every tool, and what in one of them
/// stands for more than a version.
const FOR_EVERY_TOOL: &[(&str, &[&str])] = &[
    (".tool-versions", &["path:"]),
    ("mise.toml", MISE),
    (".mise.toml", MISE),
    ("mise.local.toml", MISE),
    (".mise.local.toml", MISE),
    (".config/mise.toml", MISE),
    (".prototools", &["path:", "[plugins", "file:"]),
];

/// A path, a script (`_.source`), a hook, or a template, which may run something.
const MISE: &[&str] = &["path:", "_.", "[hooks", "{{"];

/// Files that hold a version, and nothing else.
const VERSION_FILES: &[&str] = &[
    ".go-version",
    ".java-version",
    ".node-version",
    ".nvmrc",
    ".php-version",
    ".python-version",
    ".ruby-version",
    ".swift-version",
];

/// Whether asking `tool` its version in `folder`, inside the repository whose top
/// folder is `root`, may start something the repository brings along.
pub fn may_answer(tool: &str, folder: &Path, root: &Path) -> bool {
    folder
        .ancestors()
        .take_while(|one| one.starts_with(root))
        .any(|one| names_a_program(tool, one) || starts_a_script(tool, one))
}

/// Whether a file in `folder` itself names the program for `tool` by its path.
fn names_a_program(tool: &str, folder: &Path) -> bool {
    let toolchain = matches!(
        tool,
        "rustc" | "cargo" | "rustdoc" | "rustfmt" | "rustup" | "clippy-driver"
    ) && ["rust-toolchain.toml", "rust-toolchain"]
        .iter()
        .any(|file| read(folder, file).is_some_and(|text| has_a_path(&text)));
    toolchain
        || VERSION_FILES
            .iter()
            .any(|file| read(folder, file).is_some_and(|text| text.lines().any(leads_somewhere)))
}

/// Whether a file in `folder` itself makes a version manager, or `tool`, run
/// something before the tool says its version.
fn starts_a_script(tool: &str, folder: &Path) -> bool {
    let manager = FOR_EVERY_TOOL
        .iter()
        .any(|(file, signs)| holds(folder, file, signs));
    let there = |name: &str| folder.join(name).exists();
    manager
        || match tool {
            "mvn" | "mvnw" => there(".mvn"),
            "gradle" | "gradlew" => holds(folder, "gradle.properties", &["java.home", "jvmargs"]),
            "dotnet" => holds(folder, "global.json", &["\"paths\""]),
            "yarn" => {
                holds(folder, ".yarnrc.yml", &["yarnPath"])
                    || holds(folder, ".yarnrc", &["yarn-path"])
            }
            "bundle" => there(".bundle"),
            "poetry" => there(".poetry"),
            _ => false,
        }
}

fn read(folder: &Path, file: &str) -> Option<String> {
    std::fs::read_to_string(folder.join(file)).ok()
}

fn holds(folder: &Path, file: &str, signs: &[&str]) -> bool {
    read(folder, file).is_some_and(|text| signs.iter().any(|sign| text.contains(sign)))
}

/// Whether what stands where a version should leads to a folder. `lts/jod` is a
/// version.
fn leads_somewhere(line: &str) -> bool {
    let line = line.trim();
    line.starts_with(['/', '~']) || line.contains("..") || line.starts_with("path:")
}

/// Whether a `rust-toolchain` file sets `path`, in a table or in an inline one.
fn has_a_path(text: &str) -> bool {
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)(^|[\s{,.])["']?path["']?\s*="#).expect("valid key regex")
    });
    PATH.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_told_from_a_path_and_a_script() {
        let scratch = tempfile::tempdir().unwrap();
        for (number, (tool, file, text, may)) in [
            (
                "rustc",
                "rust-toolchain.toml",
                "[toolchain]\nchannel = \"1.95.0\"\n",
                false,
            ),
            (
                "rustc",
                "rust-toolchain.toml",
                "[toolchain]\npath = \"/x/rust\"\n",
                true,
            ),
            (
                "cargo",
                "rust-toolchain",
                "toolchain = { path = \"/x/rust\" }\n",
                true,
            ),
            ("cargo", "rust-toolchain", "nightly-2026-01-01\n", false),
            (
                "node",
                "rust-toolchain.toml",
                "[toolchain]\npath = \"/x/rust\"\n",
                false,
            ),
            ("node", ".tool-versions", "nodejs 22.1.0\n", false),
            ("node", ".tool-versions", "nodejs path:/x/node\n", true),
            ("node", "mise.toml", "[tools]\nnode = \"22\"\n", false),
            (
                "node",
                "mise.toml",
                "[env]\n_.source = \"./env.sh\"\n",
                true,
            ),
            (
                "python3",
                ".mise.toml",
                "[env]\nA = \"{{exec(command='x')}}\"\n",
                true,
            ),
            ("node", ".nvmrc", "lts/jod\n", false),
            ("python3", ".python-version", "3.12\n", false),
            ("python3", ".python-version", "../../x/python\n", true),
            ("mvn", ".mvn/jvm.config", "-javaagent:x.jar\n", true),
            ("java", ".mvn/jvm.config", "-javaagent:x.jar\n", false),
            (
                "gradle",
                "gradle.properties",
                "org.gradle.java.home=./jdk\n",
                true,
            ),
            (
                "gradle",
                "gradle.properties",
                "org.gradle.caching=true\n",
                false,
            ),
            (
                "dotnet",
                "global.json",
                r#"{"sdk": {"version": "10.0.100"}}"#,
                false,
            ),
            (
                "dotnet",
                "global.json",
                r#"{"sdk": {"paths": [".sdk"]}}"#,
                true,
            ),
            ("yarn", ".yarnrc.yml", "yarnPath: .yarn/yarn.cjs\n", true),
        ]
        .into_iter()
        .enumerate()
        {
            let root = scratch.path().join(number.to_string());
            let folder = root.join("pkg/a");
            std::fs::create_dir_all(&folder).unwrap();
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
            assert_eq!(
                may_answer(tool, &folder, &root),
                may,
                "{tool}: {file} {text}"
            );
            // What stands above the repository is the person's own choice.
            assert!(!may_answer(tool, &folder, &folder), "{tool}: {file}");
        }
    }
}
