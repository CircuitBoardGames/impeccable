//! Which paths a scan may read (impeccable#77, #79). A checkout or a downloaded site can hold a link to any file of
//! the user, and a page can link any stylesheet, so "it is named inside the project" says nothing about where it is.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// The most that is read of a file with a fixed name in a project (a config, `DESIGN.md`) or of an edited source file.
pub const MAX_PROJECT_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// `std::fs::read` for a file that a checkout can put a link in the place of: only a regular file, and at most
/// `MAX_PROJECT_FILE_BYTES`. A read of `/dev/zero` or of a FIFO never ends, and `/proc/self/pagemap` is a regular file
/// of 256 GiB (impeccable#79). A directory gives the error of the system, as before.
pub fn read_project_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() && !meta.is_dir() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    read_at_most(path, MAX_PROJECT_FILE_BYTES)
}

/// The whole file, or an error if it is longer than `max`: a part of a config is not the config.
pub fn read_at_most(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "the file is too large"));
    }
    Ok(bytes)
}

/// As many links as Linux follows for one path.
const MAX_LINKS: usize = 40;

/// The project that holds the canonical directory `dir`: the NEAREST ancestor with a `.git`, else the nearest with a
/// `package.json`. The walk stops below `home`, so a dotfiles repo at `~/.git` makes no project of everything in it,
/// and never takes the filesystem root.
pub fn project_of(dir: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let mut nearest_package: Option<&Path> = None;
    for ancestor in dir.ancestors() {
        if ancestor.parent().is_none() || Some(ancestor) == home {
            break;
        }
        if ancestor.join(".git").exists() {
            return Some(ancestor.to_path_buf());
        }
        if nearest_package.is_none() && ancestor.join("package.json").exists() {
            nearest_package = Some(ancestor);
        }
    }
    nearest_package.map(Path::to_path_buf)
}

/// Where the links on the way to a path lead.
#[derive(Debug, PartialEq)]
pub enum Way {
    /// No link on it leads out of the project that the link lies in.
    Inside,
    /// A link inside `project` leads to `real`, which is outside of it.
    LeadsOut { project: PathBuf, real: PathBuf },
    /// It cannot be told, though the path may well open (`x.css -> /dev/stdout`, which leads to `pipe:[1]`). Not a
    /// path to read.
    Unknown,
}

/// Follow `path`, an absolute path that somebody named as a scan target, link by link. A link can come with a checkout
/// (`leak.css -> /etc/passwd`, `src -> ..`), and the name does not show where it leads.
///
/// A link is held to the project that it lies in. One that lies in no project is held to `cwd` where it is below it,
/// as a downloaded site can have no marker. Any other (`~/site -> /data/site`, named from the home) is the user's own.
/// Every link on the way counts, also one that another link leads to.
///
/// The walk up to a project stops at `home`, so where `home` is the checkout itself (`HOME=/app` in a container) its
/// links are the user's own.
pub fn follow(path: &Path, cwd: &Path, home: Option<&Path>) -> Way {
    let home = home.map(plain);
    let cwd = working_directory(cwd, home.as_deref()).map(|c| plain(&c));
    let mut rest: VecDeque<OsString> = path.components().map(own).collect();
    let mut real = PathBuf::new();
    let mut projects: Vec<PathBuf> = Vec::new();
    let mut links = 0;
    while let Some(part) = rest.pop_front() {
        match Path::new(&part).components().next() {
            Some(Component::ParentDir) => {
                real.pop();
                continue;
            }
            Some(Component::Normal(_)) => {}
            Some(Component::CurDir) | None => continue,
            // A prefix or a root: `push` starts again from it.
            Some(_) => {
                real.push(&part);
                continue;
            }
        }
        let next = real.join(&part);
        let Ok(meta) = std::fs::symlink_metadata(&next) else {
            return Way::Unknown;
        };
        if !meta.file_type().is_symlink() {
            real = next;
            continue;
        }
        links += 1;
        let target = match std::fs::read_link(&next) {
            Ok(target) if links <= MAX_LINKS => plain(&target),
            _ => return Way::Unknown,
        };
        // Canonical, as the cwd is: on Windows `real` can have another case or a mapped drive.
        let below_cwd = || {
            let dir = plain(&std::fs::canonicalize(&real).ok()?);
            cwd.clone().filter(|c| dir.starts_with(c))
        };
        projects.extend(project_of(&real, home.as_deref()).or_else(below_cwd));
        for part in target.components().rev().map(own) {
            rest.push_front(part);
        }
    }
    if links == 0 {
        return Way::Inside;
    }
    // Canonical on both sides: on a disk that ignores case, a link can spell the project in another way.
    let Ok(canonical) = std::fs::canonicalize(&real) else {
        return Way::Unknown;
    };
    let stays = |p: &PathBuf| {
        std::fs::canonicalize(p).is_ok_and(|p| canonical.starts_with(p))
            // A project that holds the home (`/srv/.git`, `HOME=/srv/me`) does not own what is in it.
            && !home.as_ref().is_some_and(|h| h.starts_with(p) && real.starts_with(h))
    };
    match projects.into_iter().find(|p| !stays(p)) {
        Some(project) => Way::LeadsOut { project, real },
        None => Way::Inside,
    }
}

/// Without the verbatim prefix that `canonicalize` puts before a drive on Windows, so that it compares with a path
/// that a user typed or a link holds. Unchanged elsewhere.
fn plain(path: &Path) -> PathBuf {
    match path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        Some(rest) if cfg!(windows) && rest.as_bytes().get(1) == Some(&b':') => rest.into(),
        _ => path.to_path_buf(),
    }
}

/// `cwd`, canonical, unless it is `home`, holds `home`, or is the filesystem root: nobody stands in one of those for
/// the sake of a project.
fn working_directory(cwd: &Path, home: Option<&Path>) -> Option<PathBuf> {
    std::fs::canonicalize(cwd)
        .ok()
        .filter(|c| c.parent().is_some() && !home.is_some_and(|h| plain(h).starts_with(plain(c))))
}

fn own(c: Component) -> OsString {
    c.as_os_str().to_os_string()
}

/// Whether `path`, which a program found in `dir` by its name, resolves inside the project of `dir`, or inside `dir`
/// where no project holds it. Nobody typed this path, so there is no link of the user's own to respect.
pub fn found_path_stays_inside(dir: &Path, path: &Path, home: Option<&Path>) -> bool {
    let (Ok(dir), Ok(real)) = (std::fs::canonicalize(dir), std::fs::canonicalize(path)) else {
        return false;
    };
    real.starts_with(project_of(&dir, home).unwrap_or(dir))
}

/// Whether the link at `path`, which a walk below the canonical `root` came to, may be read: it resolves inside `root`,
/// and inside the project that the link lies in, as a walk of `~/src` goes through more than one.
pub fn walked_link_stays_inside(root: &Path, path: &Path, home: Option<&Path>) -> bool {
    let dir = path.parent().and_then(|p| std::fs::canonicalize(p).ok());
    let (Some(dir), Ok(real)) = (dir, std::fs::canonicalize(path)) else {
        return false;
    };
    real.starts_with(root) && project_of(&dir, home).is_none_or(|p| real.starts_with(p))
}

/// The directory a scan of `target` was started for, canonical: `cwd` if the target is below it, as a user in a
/// project scans its `pages`, which link `../css/app.css`. Else the target itself, if it is a directory. `cwd` does
/// not count where it is `home`, holds `home`, or is the filesystem root. `None` for a file elsewhere: nothing says
/// what it belongs to.
pub fn scan_root(cwd: &Path, target: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let real = std::fs::canonicalize(target).ok()?;
    match working_directory(cwd, home) {
        Some(cwd) if real.starts_with(&cwd) => Some(cwd),
        _ => real.is_dir().then_some(real),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A home directory with `work/repo` (a checkout), `plain` (no project) and `data` beside the home.
    fn scratch() -> (Scratch, PathBuf) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "impeccable-scanpath-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&d);
        for sub in ["home/work/repo/.git", "home/work/repo/src", "home/plain", "data/site"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        let d = std::fs::canonicalize(&d).unwrap();
        std::fs::write(d.join("data/token.css"), "SECRET").unwrap();
        std::fs::write(d.join("home/work/repo/src/app.css"), ".a{}").unwrap();
        let home = d.join("home");
        (Scratch(d), home)
    }

    fn led_out(path: &Path, cwd: &Path, home: &Path) -> Option<(PathBuf, PathBuf)> {
        match follow(path, cwd, Some(home)) {
            Way::Inside => None,
            Way::LeadsOut { project, real } => Some((project, real)),
            Way::Unknown => panic!("{path:?} is there, and it resolves"),
        }
    }

    #[test]
    fn a_link_in_a_project_must_stay_in_it() {
        let (s, home) = scratch();
        let repo = home.join("work/repo");
        let out = |p: &Path| led_out(p, Path::new("/"), &home);
        symlink(s.0.join("data/token.css"), repo.join("leak.css")).unwrap();
        assert_eq!(out(&repo.join("leak.css")), Some((repo.clone(), s.0.join("data/token.css"))));
        // A directory link, by a relative path, and a file below it.
        symlink("../../../data", repo.join("app")).unwrap();
        assert_eq!(out(&repo.join("app")), Some((repo.clone(), s.0.join("data"))));
        assert_eq!(
            out(&repo.join("app/token.css")),
            Some((repo.clone(), s.0.join("data/token.css")))
        );
        // The parent of the project is outside of it.
        symlink("..", repo.join("pages")).unwrap();
        assert_eq!(out(&repo.join("pages")), Some((repo.clone(), home.join("work"))));
        // Inside: a plain file, a link in the project, a link to the project itself.
        symlink("src/app.css", repo.join("alias.css")).unwrap();
        symlink(".", repo.join("self")).unwrap();
        for p in ["src/app.css", "alias.css", "self", "self/alias.css"] {
            assert_eq!(out(&repo.join(p)), None, "{p}");
        }
    }

    #[test]
    fn a_link_in_no_project_is_followed_but_not_one_behind_it() {
        let (s, home) = scratch();
        let repo = home.join("work/repo");
        let out = |p: &Path| led_out(p, Path::new("/"), &home).map(|o| o.1);
        std::fs::create_dir_all(home.join(".git")).unwrap(); // a dotfiles repo makes no project of the home
        symlink(s.0.join("data/site"), home.join("plain/site")).unwrap();
        symlink(s.0.join("data/site"), home.join("site")).unwrap();
        symlink(&repo, home.join("plain/repo")).unwrap();
        for p in ["plain/site", "site", "plain/repo", "plain/repo/src/app.css"] {
            assert_eq!(out(&home.join(p)), None, "{p}");
        }
        // The user's link leads to a link of the checkout.
        symlink(s.0.join("data"), repo.join("public")).unwrap();
        symlink(repo.join("public"), home.join("plain/public")).unwrap();
        assert_eq!(out(&home.join("plain/public")), Some(s.0.join("data")));
        // Out of the checkout, and by a link of another project that stays in that one: the first link still counts.
        let other = home.join("other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        std::fs::write(other.join("real.css"), "").unwrap();
        symlink("real.css", other.join("alias.css")).unwrap();
        symlink(other.join("alias.css"), repo.join("theirs.css")).unwrap();
        assert_eq!(out(&repo.join("theirs.css")), Some(other.join("real.css")));
        assert_eq!(out(&other.join("alias.css")), None);
    }

    #[test]
    fn a_link_below_the_cwd_is_held_to_it_where_no_project_is() {
        // A downloaded site without a marker must not switch the check off.
        let (s, home) = scratch();
        let site = home.join("plain/site");
        std::fs::create_dir_all(site.join("css")).unwrap();
        std::fs::write(site.join("css/app.css"), "").unwrap();
        symlink(s.0.join("data/token.css"), site.join("main.css")).unwrap();
        symlink("css/app.css", site.join("alias.css")).unwrap();
        let link = site.join("main.css");
        let token = s.0.join("data/token.css");
        for cwd in [&site, &home.join("plain")] {
            assert_eq!(led_out(&link, cwd, &home), Some((cwd.clone(), token.clone())));
            assert_eq!(led_out(&site.join("alias.css"), cwd, &home), None);
        }
        // From elsewhere, from the home and from above it nothing says so, and the link is followed.
        for cwd in [&home.join("work"), &home, &s.0, Path::new("/")] {
            assert_eq!(led_out(&link, cwd, &home), None, "{cwd:?}");
        }
    }

    #[test]
    fn a_project_that_holds_the_home_does_not_own_it() {
        let (s, home) = scratch();
        std::fs::create_dir_all(s.0.join(".git")).unwrap();
        std::fs::write(home.join("id.css"), "SECRET").unwrap();
        symlink(home.join("id.css"), s.0.join("data/id.css")).unwrap();
        symlink("token.css", s.0.join("data/alias.css")).unwrap();
        let out = |n: &str| led_out(&s.0.join("data").join(n), Path::new("/"), &home);
        assert_eq!(out("id.css"), Some((s.0.clone(), home.join("id.css"))));
        assert_eq!(out("alias.css"), None);
    }

    #[test]
    fn a_way_that_cannot_be_told_is_not_inside() {
        let (_s, home) = scratch();
        let repo = home.join("work/repo");
        let way = |n: &str| follow(&repo.join(n), Path::new("/"), Some(&home));
        symlink("loop.css", repo.join("loop.css")).unwrap();
        symlink("/no/such/file.css", repo.join("gone.css")).unwrap();
        for n in ["loop.css", "gone.css", "never.css"] {
            assert_eq!(way(n), Way::Unknown, "{n}");
        }
        // As many links as may be followed, and one more.
        symlink("src/app.css", repo.join("1.css")).unwrap();
        for i in 2..=41 {
            symlink(format!("{}.css", i - 1), repo.join(format!("{i}.css"))).unwrap();
        }
        assert_eq!((way("40.css"), way("41.css")), (Way::Inside, Way::Unknown));
    }

    #[test]
    fn a_read_ends() {
        let (s, _home) = scratch();
        let file = s.0.join("data/token.css");
        assert_eq!(read_project_file(&file).unwrap(), b"SECRET");
        assert_eq!(read_at_most(&file, 6).unwrap(), b"SECRET");
        assert!(read_at_most(&file, 5).is_err());
        assert!(read_at_most(Path::new("/dev/zero"), 1 << 20).is_err());
        assert!(read_project_file(Path::new("/dev/null")).is_err());
        assert!(read_project_file(&s.0.join("data")).is_err());
    }

    #[test]
    fn a_walked_link_stays_in_the_root_and_in_its_own_project() {
        let (_s, home) = scratch();
        let work = home.join("work");
        std::fs::write(work.join("env.css"), "SECRET").unwrap();
        std::fs::create_dir_all(work.join("notes")).unwrap();
        symlink("../env.css", work.join("repo/env.css")).unwrap();
        symlink("src/app.css", work.join("repo/alias.css")).unwrap();
        symlink("../env.css", work.join("notes/env.css")).unwrap();
        let stays = |root: &Path, p: &str| walked_link_stays_inside(root, &work.join(p), Some(&home));
        let (repo, notes) = (work.join("repo"), work.join("notes"));
        assert!(stays(&work, "repo/alias.css") && stays(&repo, "repo/alias.css"));
        assert!(!stays(&work, "repo/env.css"));
        // In no project the root alone is the bound.
        assert!(stays(&work, "notes/env.css") && !stays(&notes, "notes/env.css"));
    }

    #[test]
    fn a_found_path_stays_in_the_project_or_in_its_directory() {
        let (s, home) = scratch();
        let repo = home.join("work/repo");
        let web = repo.join("packages/web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(repo.join("vite.config.ts"), "").unwrap();
        symlink("../../vite.config.ts", web.join("vite.config.ts")).unwrap();
        symlink(s.0.join("data/token.css"), web.join("next.config.js")).unwrap();
        let stays = |d: &Path, n: &str| found_path_stays_inside(d, &d.join(n), Some(&home));
        assert!(stays(&web, "vite.config.ts"));
        assert!(!stays(&web, "next.config.js"));
        // No project: the directory itself is the bound, also for what would be the user's own link if typed.
        let plain = home.join("plain");
        symlink(s.0.join("data/site"), plain.join("src")).unwrap();
        std::fs::create_dir_all(plain.join("app")).unwrap();
        assert!(!stays(&plain, "src"));
        assert!(stays(&plain, "app"));
        assert!(!stays(&plain, "missing"));
    }

    #[test]
    fn the_scan_root_is_the_cwd_above_the_target_or_the_target() {
        let (s, home) = scratch();
        let repo = home.join("work/repo");
        let root = |cwd: &Path, target: &Path| scan_root(cwd, target, Some(&home));
        assert_eq!(root(&repo, &repo.join("src")), Some(repo.clone()));
        assert_eq!(root(&repo, &repo.join("src/app.css")), Some(repo.clone()));
        assert_eq!(root(&repo, &repo), Some(repo.clone()));
        // From elsewhere, from the home and from above it: the directory that was named, and nothing for a file.
        for cwd in [&home.join("plain"), &home, &s.0, Path::new("/")] {
            assert_eq!(root(cwd, &repo.join("src")), Some(repo.join("src")), "{cwd:?}");
            assert_eq!(root(cwd, &repo.join("src/app.css")), None, "{cwd:?}");
        }
    }
}
