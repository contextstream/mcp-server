//! Whether a path stays in its folder once links are followed: the one rule for every place
//! that joins a name from a repository or from the service to a local folder.
//!
//! Both sides are resolved. A link that leads to another place in the same folder is a normal
//! part of a repository, and the folder itself is often reached through a link (`/tmp` on
//! macOS, a home on another disk).

use std::path::{Component, Path, PathBuf};

/// Whether `path` is inside `root` once links are followed, on both sides. A path that is not
/// on disk, such as a deleted file, is judged by its nearest folder that is.
pub fn resolves_inside(path: &Path, root: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    let Ok(root) = root.canonicalize() else {
        // No folder, so no file in it to read either.
        return !path.exists();
    };
    for place in path.ancestors() {
        match place.canonicalize() {
            Ok(real) => return real.starts_with(&root),
            // A link to nothing leads somewhere all the same: a write would go there.
            Err(error) if matches!(error.kind(), NotFound | NotADirectory) => {
                if place.symlink_metadata().is_ok_and(|meta| meta.is_symlink()) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    false
}

/// Whether `path`, named inside a checkout, is a file outside it: a link in the checkout, or a
/// linked folder on the way, leads out. The checkout is the nearest folder above `path` that
/// holds `.git`, else `folder` when `path` is named inside that. A path named outside both is
/// the caller's own choice of file, and `false`.
pub fn leaves_checkout(path: &Path, folder: Option<&Path>) -> bool {
    let named = by_name(path);
    let checkout = named
        .ancestors()
        .skip(1)
        .find(|above| above.join(".git").symlink_metadata().is_ok())
        .map(Path::to_path_buf)
        .or_else(|| {
            let folder = by_name(folder?);
            let real = folder.canonicalize().ok();
            std::iter::once(folder)
                .chain(real)
                .find(|folder| named.starts_with(folder))
        });
    checkout.is_some_and(|checkout| !resolves_inside(&named, &checkout))
}

/// Whether `relative` passes through a link below `root`, or is one.
#[cfg(any(not(unix), test))]
pub(crate) fn passes_through_link(root: &Path, relative: &Path) -> bool {
    let mut place = root.to_path_buf();
    relative.components().any(|part| {
        place.push(part);
        place.symlink_metadata().is_ok_and(|meta| meta.is_symlink())
    })
}

/// `path` made absolute, its `.` and `..` taken by name.
fn by_name(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut named = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                named.pop();
            }
            Component::CurDir => {}
            other => named.push(other),
        }
    }
    named
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// `<base>/repo` (a checkout, with `docs/guide.md`) beside `<base>/private/notes.md`.
    fn checkout() -> (tempfile::TempDir, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let repo = base.path().join("repo");
        for folder in ["repo/.git", "repo/docs", "private"] {
            std::fs::create_dir_all(base.path().join(folder)).unwrap();
        }
        std::fs::write(repo.join("docs/guide.md"), "guide").unwrap();
        std::fs::write(base.path().join("private/notes.md"), "private").unwrap();
        (base, repo)
    }

    #[test]
    fn a_link_out_of_the_checkout_is_not_inside_and_one_within_it_is() {
        let (base, repo) = checkout();
        symlink("docs/guide.md", repo.join("within.md")).unwrap();
        symlink("../private/notes.md", repo.join("out.md")).unwrap();
        symlink("../private", repo.join("folder")).unwrap();
        symlink("../private/not-yet", repo.join("dangling")).unwrap();

        for inside in ["within.md", "docs/guide.md", "docs/deleted.md"] {
            assert!(resolves_inside(&repo.join(inside), &repo), "{inside}");
            assert!(!leaves_checkout(&repo.join(inside), None), "{inside}");
        }
        for outside in ["out.md", "folder/notes.md", "folder/new.md", "dangling"] {
            assert!(!resolves_inside(&repo.join(outside), &repo), "{outside}");
            assert!(leaves_checkout(&repo.join(outside), None), "{outside}");
        }
        assert!(!resolves_inside(&repo.join("../private/notes.md"), &repo));
        // A file named outside any checkout is the caller's choice.
        assert!(!leaves_checkout(
            &base.path().join("private/notes.md"),
            Some(&repo)
        ));
    }

    #[test]
    fn a_checkout_reached_through_a_link_is_the_same_checkout() {
        let (base, repo) = checkout();
        let linked = base.path().join("linked");
        symlink(&repo, &linked).unwrap();
        symlink("../private/notes.md", repo.join("out.md")).unwrap();
        assert!(resolves_inside(&linked.join("docs/guide.md"), &repo));
        assert!(resolves_inside(&repo.join("docs/guide.md"), &linked));
        assert!(!leaves_checkout(&linked.join("docs/guide.md"), Some(&repo)));
        assert!(leaves_checkout(&linked.join("out.md"), Some(&repo)));
    }

    #[test]
    fn a_folder_without_git_is_its_own_checkout() {
        let (_base, repo) = checkout();
        std::fs::remove_dir(repo.join(".git")).unwrap();
        symlink("../private/notes.md", repo.join("out.md")).unwrap();
        assert!(leaves_checkout(&repo.join("out.md"), Some(&repo)));
        assert!(!leaves_checkout(&repo.join("docs/guide.md"), Some(&repo)));
    }

    #[test]
    fn a_link_on_the_way_is_seen() {
        let (_base, repo) = checkout();
        symlink("docs", repo.join("manual")).unwrap();
        assert!(passes_through_link(&repo, Path::new("manual/guide.md")));
        assert!(!passes_through_link(&repo, Path::new("docs/guide.md")));
    }
}
