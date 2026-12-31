//! Git repository layout, read from disk. Nothing here spawns `git`: the hook
//! runs on every edit, and git may not be installed.

use crate::jsp;
use crate::scan_path::read_project_file;
use std::path::Path;

/// A checkout can hold a link to a file without an end where these are.
fn read_text(path: &str) -> Option<String> {
    String::from_utf8(read_project_file(Path::new(path)).ok()?).ok()
}

/// The gitdir of the checkout at `dir`: `<dir>/.git` itself when it is a
/// directory, or the path a `.git` file names after `gitdir:` (a linked
/// worktree or a submodule), resolved against `dir`.
pub fn git_dir(dir: &str) -> Option<String> {
    let dot_git = jsp::join(&[dir, ".git"]);
    if std::path::Path::new(&dot_git).is_dir() {
        return Some(dot_git);
    }
    let raw = read_text(&dot_git)?;
    let (key, path) = raw.trim().split_once(':')?;
    key.eq_ignore_ascii_case("gitdir").then(|| jsp::resolve(dir, &[path.trim()]))
}

/// The shared directory a linked worktree's gitdir names in its `commondir`
/// file, relative to itself. `None` for any other gitdir: a main checkout's or
/// a submodule's is its own common dir.
pub fn common_dir(git_dir: &str) -> Option<String> {
    let raw = read_text(&jsp::join(&[git_dir, "commondir"]))?;
    Some(jsp::resolve(git_dir, &[raw.trim()]))
}

/// The `info/exclude` git reads for the repository whose gitdir is the
/// absolute path `git_dir`. Git ignores a linked worktree's own `info`.
pub fn info_exclude(git_dir: &str) -> String {
    let common = common_dir(git_dir).unwrap_or_else(|| git_dir.to_string());
    jsp::join(&[&common, "info", "exclude"])
}

/// The main checkout of the linked worktree at `dir`: the parent of the
/// common dir its gitdir names, when that parent's own `.git` is the common
/// dir. A bare or separate-git-dir repository has no such checkout.
pub fn linked_worktree_checkout(dir: &str) -> Option<String> {
    let common = common_dir(&git_dir(dir)?)?;
    let checkout = jsp::dirname(&common);
    (git_dir(&checkout).as_deref() == Some(common.as_str())).then_some(checkout)
}

/// The header line of every `.gitignore` the engine writes into a runtime
/// directory of the user's project.
pub const RUNTIME_IGNORE_HEADER: &str = "# Written by Impeccable: local runtime state, never committed.";

/// Makes sure `<dir>/.gitignore` ignores each of `patterns`, creating the
/// directory and the file when missing and appending only the patterns it
/// lacks, so it is cheap to call on every write and leaves the user's own
/// lines alone. A directory whose files are all runtime state passes `*`,
/// which also ignores the `.gitignore` itself, so no new file in it, the
/// ignore file included, reaches a commit. Files git already tracks stay
/// tracked: see `serve_question::tracked_runtime_notice`.
/// Best effort: a failure never fails the write it guards.
///
/// Nothing is written through a link that a checkout can hold (impeccable#163): not where the file is one, and not below
/// `.impeccable`, also where it stays in the project: with `.impeccable/mocks -> ..` the `*` would be for all of it. A directory
/// outside of any `.impeccable` is the user's own setting. False says that a link stood in the way, for a caller that writes there all
/// the same: git then sees what it writes (impeccable#171, D10).
pub fn ensure_dir_ignored(dir: &str, patterns: &[&str]) -> bool {
    let file = jsp::join(&[dir, ".gitignore"]);
    if through_a_link(Path::new(dir)) {
        return false;
    }
    let current = match std::fs::symlink_metadata(&file) {
        Ok(meta) if !meta.is_file() => return !meta.is_symlink(),
        // What cannot be read is not written anew: it holds the user's lines.
        Ok(_) => match read_text(&file) {
            Some(text) => text,
            None => return true,
        },
        Err(_) => String::new(),
    };
    let have: Vec<&str> = current.lines().map(str::trim).collect();
    let missing: Vec<&str> = patterns.iter().copied().filter(|p| !have.contains(p)).collect();
    if missing.is_empty() {
        return true;
    }
    let mut next = current.clone();
    if next.is_empty() {
        next.push_str(RUNTIME_IGNORE_HEADER);
        next.push('\n');
    } else if !next.ends_with('\n') {
        next.push('\n');
    }
    for p in missing {
        next.push_str(p);
        next.push('\n');
    }
    let _ = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&file, next));
    true
}

/// Whether `path` is or lies in a link below the folder of its `.impeccable`, or that folder is one that leads out of the project or
/// around itself. `.impeccable -> config/impeccable` is a project's own choice, and `-> src` would make its source runtime output.
pub fn through_a_link(path: &Path) -> bool {
    // Each of them: `.impeccable/mocks -> ..` has the project's own `.impeccable` in it once more.
    path.ancestors().filter(|d| d.file_name().is_some_and(|n| n == ".impeccable")).any(|own| is_through_a_link_below(path, own))
}

fn is_through_a_link_below(path: &Path, own: &Path) -> bool {
    let is_link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink());
    if path.ancestors().take_while(|d| *d != own).any(is_link) {
        return true;
    }
    let is_ours = || {
        let holder = std::fs::canonicalize(own.parent()?).ok()?;
        let real = std::fs::canonicalize(own).ok()?;
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).and_then(|home| std::fs::canonicalize(home).ok());
        let project = crate::scan_path::project_of(&holder, home.as_deref()).unwrap_or_else(|| holder.clone());
        let in_git = real.components().any(|c| c.as_os_str().eq_ignore_ascii_case(".git"));
        let is_named_so = real.file_name()?.to_string_lossy().contains("impeccable");
        Some(real.starts_with(project) && is_named_so && !holder.starts_with(&real) && !in_git)
    };
    is_link(own) && is_ours() != Some(true)
}

/// Undoes [`ensure_dir_ignored`] for `patterns` when a project opts in to
/// committing that directory: removes only those lines (and the header when
/// nothing else is left), keeps every line the user wrote, and deletes the
/// file when it held only what the engine put there. Best effort.
pub fn release_dir_ignored(dir: &str, patterns: &[&str]) {
    if through_a_link(Path::new(dir)) {
        return; // nor was anything written there: see `ensure_dir_ignored`
    }
    let file = jsp::join(&[dir, ".gitignore"]);
    let Ok(current) = std::fs::read_to_string(&file) else { return };
    if !current.lines().next().is_some_and(|l| l.trim() == RUNTIME_IGNORE_HEADER) {
        return; // not a file the engine wrote
    }
    let kept: Vec<&str> = current
        .lines()
        .skip(1)
        .filter(|l| !patterns.contains(&l.trim()))
        .collect();
    if kept.iter().all(|l| l.trim().is_empty()) {
        let _ = std::fs::remove_file(&file);
    } else if kept.len() + 1 != current.lines().count() {
        let _ = std::fs::write(&file, format!("{RUNTIME_IGNORE_HEADER}\n{}\n", kept.join("\n")));
    }
}


/// The comps (`.impeccable/mocks/`) and captures (`.impeccable/review/`) of
/// a design round are runtime output the agent writes with its own tools, so
/// every engine verb that precedes those writes makes both ignore themselves.
pub fn ignore_runtime_output(root: &str) {
    for dir in [".impeccable/mocks", ".impeccable/review"] {
        ensure_dir_ignored(&jsp::join(&[root, dir]), &["*"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_exclude_follows_a_linked_worktrees_commondir() {
        let base = std::env::temp_dir().join(format!("impeccable-common-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let tmp = base.to_string_lossy().into_owned();

        let plain = jsp::join(&[&tmp, "plain", ".git"]);
        assert_eq!(info_exclude(&plain), jsp::join(&[&plain, "info", "exclude"]));

        let worktree_git = jsp::join(&[&tmp, "repo", ".git", "worktrees", "wt"]);
        std::fs::create_dir_all(&worktree_git).unwrap();
        std::fs::write(jsp::join(&[&worktree_git, "commondir"]), "../..\n").unwrap();
        assert_eq!(
            info_exclude(&worktree_git),
            jsp::join(&[&tmp, "repo", ".git", "info", "exclude"])
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn linked_worktree_checkout_needs_a_git_file_whose_gitdir_has_commondir() {
        let base = std::env::temp_dir().join(format!("impeccable-common-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let tmp = base.to_string_lossy().into_owned();
        let at = |parts: &[&str]| jsp::join(&[&[tmp.as_str()], parts].concat());

        let linked_git = at(&["repo", ".git", "worktrees", "wt"]);
        std::fs::create_dir_all(&linked_git).unwrap();
        std::fs::write(jsp::join(&[&linked_git, "commondir"]), "../..\n").unwrap();
        std::fs::create_dir_all(at(&["abs"])).unwrap();
        std::fs::write(at(&["abs", ".git"]), format!("gitdir: {}\n", linked_git)).unwrap();
        let checkout = Some(at(&["repo"]));
        assert_eq!(linked_worktree_checkout(&at(&["abs"])), checkout);

        std::fs::create_dir_all(at(&["rel"])).unwrap();
        std::fs::write(at(&["rel", ".git"]), "GitDir: ../repo/.git/worktrees/wt\r\n").unwrap();
        assert_eq!(linked_worktree_checkout(&at(&["rel"])), checkout);

        std::fs::create_dir_all(at(&["plain", ".git"])).unwrap();
        assert_eq!(git_dir(&at(&["plain"])), Some(at(&["plain", ".git"])));
        assert_eq!(linked_worktree_checkout(&at(&["plain"])), None);

        std::fs::create_dir_all(at(&["repo", ".git", "modules", "sub"])).unwrap();
        std::fs::create_dir_all(at(&["repo", "sub"])).unwrap();
        std::fs::write(at(&["repo", "sub", ".git"]), "gitdir: ../.git/modules/sub\n").unwrap();
        assert_eq!(linked_worktree_checkout(&at(&["repo", "sub"])), None);

        let bare_git = at(&["bare.git", "worktrees", "wt"]);
        std::fs::create_dir_all(&bare_git).unwrap();
        std::fs::write(jsp::join(&[&bare_git, "commondir"]), "../..\n").unwrap();
        std::fs::create_dir_all(at(&["unrelated", "wt"])).unwrap();
        std::fs::write(at(&["unrelated", "wt", ".git"]), format!("gitdir: {}\n", bare_git)).unwrap();
        assert_eq!(linked_worktree_checkout(&at(&["unrelated", "wt"])), None);

        // --separate-git-dir: the checkout's `.git` is a file naming the common dir.
        let sep_git = at(&["sep.git", "worktrees", "wt"]);
        std::fs::create_dir_all(&sep_git).unwrap();
        std::fs::write(jsp::join(&[&sep_git, "commondir"]), "../..\n").unwrap();
        std::fs::create_dir_all(at(&["sep"])).unwrap();
        std::fs::write(at(&["sep", ".git"]), format!("gitdir: {}\n", at(&["sep.git"]))).unwrap();
        std::fs::write(at(&["unrelated", "wt", ".git"]), format!("gitdir: {}\n", sep_git)).unwrap();
        assert_eq!(linked_worktree_checkout(&at(&["unrelated", "wt"])), None);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ensure_dir_ignored_writes_once_and_keeps_user_lines() {
        let dir = std::env::temp_dir().join(format!("impeccable-ignore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = dir.join("q").to_string_lossy().into_owned();
        ensure_dir_ignored(&d, &["*"]);
        let file = dir.join("q/.gitignore");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), format!("{}\n*\n", RUNTIME_IGNORE_HEADER));
        ensure_dir_ignored(&d, &["*"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), format!("{}\n*\n", RUNTIME_IGNORE_HEADER), "idempotent");
        std::fs::write(&file, "mine.txt").unwrap();
        ensure_dir_ignored(&d, &["state.json"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine.txt\nstate.json\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// impeccable#163: a checkout can commit a link where the file or a folder on the way to it is.
    #[cfg(unix)]
    #[test]
    fn ensure_dir_ignored_writes_through_no_link() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("impeccable-ignore-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let own = base.join("project/.impeccable");
        std::fs::create_dir_all(own.join("critique")).unwrap();
        std::fs::write(base.join("bashrc"), "mine\n").unwrap();
        symlink("../../../bashrc", own.join("critique/.gitignore")).unwrap();
        symlink("../../nothing", own.join("review")).unwrap();
        symlink("../..", own.join("mocks")).unwrap();
        symlink("..", own.join("questions")).unwrap();
        for dir in ["critique", "review", "mocks", "mocks/world-cards", "questions"] {
            ensure_dir_ignored(&own.join(dir).to_string_lossy(), &["*"]);
        }
        assert_eq!(std::fs::read_to_string(base.join("bashrc")).unwrap(), "mine\n");
        for gone in [".gitignore", "nothing", "world-cards", "project/.gitignore"] {
            assert!(!base.join(gone).exists(), "{gone}");
        }

        std::fs::create_dir_all(base.join("linked")).unwrap();
        symlink("../linked", base.join("project/packages")).unwrap();
        ensure_dir_ignored(&base.join("project/packages/.impeccable/mocks").to_string_lossy(), &["*"]);
        assert!(base.join("linked/.impeccable/mocks/.gitignore").is_file(), "a link above is the project's own layout");

        // The folder itself: within the project it is the project's own choice, but not around itself, and not out of it.
        // In a project that has the name itself, a link around itself ends at a folder of the right name.
        for (project, to, is_written) in [
            ("other", "../impeccable-state", true),
            ("other", "../src", false),
            ("other", ".", false),
            ("other", "..", false),
            ("other", "../..", false),
            ("other", "../../impeccable-elsewhere", false),
            ("my-impeccable", "../impeccable-state", true),
            ("my-impeccable", "..", false),
        ] {
            let folder = base.join(project);
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(folder.join(".git")).unwrap();
            for dir in ["impeccable-state", "src", "../impeccable-elsewhere"] {
                std::fs::create_dir_all(folder.join(dir)).unwrap();
            }
            std::fs::create_dir_all(folder.join("app")).unwrap();
            symlink(to, folder.join("app/.impeccable")).unwrap();
            ensure_dir_ignored(&folder.join("app/.impeccable/mocks").to_string_lossy(), &["*"]);
            assert_eq!(folder.join("app/.impeccable/mocks/.gitignore").exists(), is_written, "{project}: {to}");
        }

        std::fs::write(own.join("notes"), b"caf\xe9\n").unwrap();
        std::fs::create_dir_all(own.join("build")).unwrap();
        std::fs::rename(own.join("notes"), own.join("build/.gitignore")).unwrap();
        ensure_dir_ignored(&own.join("build").to_string_lossy(), &["state.json"]);
        assert_eq!(std::fs::read(own.join("build/.gitignore")).unwrap(), b"caf\xe9\n", "no UTF-8, so not written anew");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_the_projects_own_state_is_seen() {
        let base = std::env::temp_dir().join(format!("impeccable-own-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let own = base.join("project/.impeccable");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("design.json"), "{}").unwrap();
        std::os::unix::fs::symlink("..", own.join("mocks")).unwrap();
        let again = own.join("mocks/.impeccable/design.json");
        assert!(again.is_file(), "control: it is the design.json of the project");
        assert!(through_a_link(&again));
        assert!(!through_a_link(&own.join("design.json")));
        // A project that lies in such a folder is a project like any other.
        let inner = own.join("checkout/.impeccable/mocks");
        std::fs::create_dir_all(&inner).unwrap();
        assert!(!through_a_link(&inner));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ignore_runtime_output_covers_mocks_and_review() {
        let dir = std::env::temp_dir().join(format!("impeccable-runtime-ignore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ignore_runtime_output(&dir.to_string_lossy());
        for runtime in ["mocks", "review"] {
            let file = dir.join(".impeccable").join(runtime).join(".gitignore");
            assert_eq!(std::fs::read_to_string(file).unwrap(), format!("{}\n*\n", RUNTIME_IGNORE_HEADER));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
